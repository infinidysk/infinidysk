import type { Page } from "@playwright/test";
import { type Schemas, expect, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN } from "./routes";

// Finished jobs one millisecond apart, with synthetic identifiers as their display names.
function finished(n: number): Schemas["HistoryJob"] {
  const id = `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`;
  return {
    id,
    name: id,
    file_name: "<release-name>",
    path: `/content/${id}`,
    status: "completed",
    category: "",
    created_at: Date.UTC(2026, 11, 20) + n,
    total_bytes: 1_000_000,
    download_seconds: 1,
    has_nzb: true,
  };
}

const older = finished(1);
const newest = finished(2);
const incoming = finished(3);

// Both tabs read the same history. The unfiltered limit=1 probe still finds a job when
// the main list is empty, so Queue can distinguish hidden imports from an empty install.
async function serveHistory(page: Page) {
  const jobs = [newest, older];
  await page.context().route((url) => url.pathname === "/api/v1/history", (route) => {
    const query = new URL(route.request().url()).searchParams;
    const after = query.get("finished_after_ms");
    const offset = Number(query.get("offset") ?? 0);
    const limit = Number(query.get("limit") ?? 50);
    const matches = after === null ? jobs : jobs.filter((job) => job.created_at > Number(after));
    return route.fulfill({ json: matches.slice(offset, offset + limit) });
  });
  return jobs;
}

const row = (page: Page, job: Schemas["HistoryJob"]) => page.getByRole("link", { name: job.name });
const mark = (page: Page) => page.getByRole("button", { name: msg("queue.action.mark_seen"), exact: true });
const showAll = (page: Page) => page.getByRole("button", { name: msg("queue.seen.show_all") });
const quiet = (page: Page) => page.getByText(msg("queue.quiet.no_new_imports"));
const undo = (page: Page) => page.getByRole("button", { name: msg("queue.toast.undo") });
const marker = (page: Page) => page.evaluate(() => localStorage.getItem("infinidysk.queue.seen-through"));

test("Undo and Show all restore finished imports while a new import stays visible", async ({ signedIn: page }) => {
  const jobs = await serveHistory(page);
  await page.goto(MAIN.queue.path);
  await expect(row(page, older)).toBeVisible();
  await expect(row(page, newest)).toBeVisible();
  await mark(page).click();
  await expect(quiet(page)).toBeVisible();
  await expect(showAll(page)).toBeVisible();
  expect(await marker(page)).toBe(String(newest.created_at));
  await undo(page).click();
  await expect(row(page, older)).toBeVisible();
  await expect(row(page, newest)).toBeVisible();
  expect(await marker(page)).toBeNull();

  await mark(page).click();
  await expect(quiet(page)).toBeVisible();
  jobs.unshift(incoming);
  await page.reload();
  await expect(row(page, incoming)).toBeVisible();
  await expect(row(page, newest)).toHaveCount(0);
  await expect(page.getByText(msg("queue.seen.hidden"))).toBeVisible();
  await showAll(page).click();
  for (const job of jobs) await expect(row(page, job)).toBeVisible();
  expect(await marker(page)).toBeNull();
});

test("Queue follows another tab and a stale Undo cannot clear a later mark of the same jobs", async ({ signedIn: page, context }) => {
  await serveHistory(page);
  const now = Date.UTC(2026, 11, 20, 12);
  await page.clock.install({ time: now - 30_000 });
  const other = await context.newPage();
  for (const tab of [page, other]) {
    await tab.goto(MAIN.queue.path);
    await expect(row(tab, newest)).toBeVisible();
  }
  // The clock covers both tabs. Allow the history queries to render without aging out Undo.
  await page.clock.pauseAt(now);
  await mark(page).click();
  await expect.poll(async () => {
    await page.clock.runFor(50);
    return Promise.all([quiet(page).count(), quiet(other).count()]);
  }).toEqual([1, 1]);
  await expect(undo(page)).toBeVisible();

  // Both tabs now have both history lists cached. Switching between them needs no timer ticks.
  await showAll(other).click();
  await expect(row(page, newest)).toBeVisible();
  await mark(other).click();
  await expect(quiet(page)).toBeVisible();
  await undo(page).click();
  expect(await marker(page)).toBe(String(newest.created_at));
  await expect(quiet(page)).toBeVisible();
  await expect(quiet(other)).toBeVisible();
  expect(await other.pageErrors(), "uncaught exceptions in the second tab").toEqual([]);
});

test("the Overview Arr warning opens Queue with the download issues expanded", async ({ signedIn: page }) => {
  const reason = "Import requires a decision"; // Message from the Arr.
  const status: Schemas["ArrStatus"] = {
    categories: [],
    instances: [
      {
        id: "00000000-0000-4000-8000-000000000004",
        name: "Arr",
        clients: [],
        torrent_clients: [],
        warnings: [],
        queue_issues: [{ kind: "download", title: "<release-name>", messages: [reason] }],
      },
    ],
  };
  await page.route("/api/v1/arr/status", (route) => route.fulfill({ json: status }));
  await page.goto(MAIN.overview.path);
  await page.getByRole("link", { name: msg("overview.attention.arr_needs_you", { count: 1 }), exact: true }).click();
  await expect(page).toHaveURL(`${MAIN.queue.path}#arr-issues`);
  await expect(page.getByRole("button", { name: msg("queue.issues.downloads") })).toHaveAttribute("aria-expanded", "true");
  await expect(page.getByText(reason, { exact: true })).toBeVisible();
  // It covers torrents too, so their tab tells the same.
  await page.goto("/queue/torrents");
  await expect(page.getByText(msg("queue.issues.needs_you", { count: 1 }), { exact: true })).toBeVisible();
});
