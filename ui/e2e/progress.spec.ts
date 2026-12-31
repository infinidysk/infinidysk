// What a running import shows in the queue. No import runs here: the answers about it are faked.

import type { Page } from "@playwright/test";
import { type Schemas, api, expect, settled, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN } from "./routes";

type Import = { percent: number; eta_ms: number | null; idle_ms: number; waiting: boolean };

/** Opens the queue with one import that runs as `state` says. The step is text the server writes. */
async function openQueue(page: Page, state: Import) {
  const id = "00000000-0000-4000-8000-000000000001";
  const sample = { ...(await api(page).get("/api/v1/live")).json<object>(), imports: [{ id, step: "Measuring files", ...state }] };
  const job = { id, name: "example-import", file_name: "example.nzb", category: "tv", status: "importing", created_at: Date.now() - 60_000 };
  await page.route("**/api/v1/queue", (route) =>
    route.fulfill({ json: [{ ...job, total_bytes: 4_000_000_000, priority: 0, attempts: 1, stuck_count: 0 }] }),
  );
  await page.route("**/api/v1/live", (route) => route.fulfill({ json: sample }));
  await page.route("**/api/v1/events", (route) =>
    route.fulfill({ status: 200, contentType: "text/event-stream", body: `retry: 1000\n\nevent: live\ndata: ${JSON.stringify(sample)}\n\n` }),
  );
  await page.goto(MAIN.queue.path);
  await settled(page);
  return page.getByRole("row").filter({ hasText: job.name });
}

test("a running import shows its step, how far it is and the time left, without a tooltip", async ({ signedIn: page }) => {
  const row = await openQueue(page, { percent: 41, eta_ms: 112_000, idle_ms: 0, waiting: false });
  await expect(row.getByText("Measuring files", { exact: true })).toBeVisible();
  await expect(row.getByText("41%")).toBeVisible();
  await expect(row.getByText(msg("progress.time_left", { time: "1 min 52 s" }))).toBeVisible();
  await expect(row.getByRole("progressbar", { name: msg("queue.importing.bar", { name: "example-import" }) })).toHaveAttribute("aria-valuenow", "41");
});

test("an import that hangs says for how long, instead of a time left that is not true", async ({ signedIn: page }) => {
  const row = await openQueue(page, { percent: 99, eta_ms: 9_000, idle_ms: 240_000, waiting: false });
  await expect(row.getByText(msg("progress.idle", { time: "4 min" }))).toBeVisible();
  await expect(row.getByText(msg("progress.time_left", { time: "9 s" }))).toHaveCount(0);
});

test("an import that waits for its turn does not look stuck", async ({ signedIn: page }) => {
  const row = await openQueue(page, { percent: 12, eta_ms: 600_000, idle_ms: 900_000, waiting: true });
  await expect(row.getByText(msg("progress.waiting"))).toBeVisible();
  await expect(row.getByText(msg("progress.idle", { time: "15 min" }))).toHaveCount(0);
});

test("a library conversion moves its bar only while it runs", async ({ signedIn: page }) => {
  const view = (await api(page).get("/api/v1/library")).json<Schemas["LibraryView"]>();
  let state: Schemas["LibraryView"]["state"] = "running";
  await page.route("**/api/v1/library", (route) => route.fulfill({ json: { ...view, state, progress: { ...view.progress, phase: "walking", done: 0, total: 0 } } }));
  await page.goto("/settings/library");
  // The amount is not known yet.
  const bar = page.locator("form").getByRole("progressbar");
  await expect(bar).toBeVisible();
  await expect(bar).not.toHaveAttribute("aria-valuenow");
  for (state of ["waiting", "cancelled"] as const) {
    await page.reload();
    await expect(bar, state).toHaveAttribute("aria-valuenow", "0");
  }
});
