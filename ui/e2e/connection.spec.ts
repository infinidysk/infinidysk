// What the page says when the server is away, and what it must not lose meanwhile.

import type { Page } from "@playwright/test";
import { type Schemas, api, compact, expect, openAccountMenu, settled, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN } from "./routes";

/** Longer than `PROBE_MS` in `src/connection.ts`, after which the page asks the server itself. */
const SILENCE_MS = 12_000;

/**
 * Stands between the page and the server, as a reverse proxy does. `away` answers every API request with an error page,
 * `held` lets everything through but the events. The page's clock is a fake one, so a test does not wait for real.
 */
async function behindProxy(page: Page) {
  const proxy = { away: false, held: false };
  const sample = (await api(page).get("/api/v1/live")).text;
  await page.clock.install();
  await page.route("**/api/v1/**", (route) => {
    if (proxy.away) return route.fulfill({ status: 502, contentType: "text/html", body: "<h1>502 Bad Gateway</h1>" });
    if (new URL(route.request().url()).pathname !== "/api/v1/events") return route.fallback();
    // Each answer ends, and the browser asks for the next one a second later.
    const event = proxy.held ? ": held back" : `event: live\ndata: ${sample}`;
    return route.fulfill({ status: 200, contentType: "text/event-stream", body: `retry: 1000\n\n${event}\n\n` });
  });
  return proxy;
}

const notice = (page: Page) => page.getByText(msg("connection.lost.title"), { exact: true });

/** The server's own text for a read that fails. */
const FAULT = "the fixture fails";
const ID = "00000000-0000-4000-8000-000000000001";

/** Makes the page read everything again, as after a lost network, until `path` answers with `status`. */
async function readAgain(page: Page, path: string, status: number) {
  // More than once, because the page joins a request that is on its way already, and that one has the answer from before.
  await expect(async () => {
    const read = page.waitForResponse((response) => new URL(response.url()).pathname === path && response.status() === status, { timeout: 2_000 });
    await page.context().setOffline(true);
    await page.context().setOffline(false);
    await read;
  }).toPass();
}

/** Lets a read that worked fail from now on. Returns how to let it work again. */
async function failRefresh(page: Page, path: string, error = FAULT) {
  const at = (url: URL) => url.pathname === path;
  await page.route(at, (route) => route.fulfill({ status: 500, json: { error } }));
  await readAgain(page, path, 500);
  return () => page.unroute(at);
}

test("a server that is away is named, and an edit on the page survives until it is back", async ({ signedIn: page }) => {
  const proxy = await behindProxy(page);
  await page.goto("/settings/network");
  await settled(page);
  const field = page.getByRole("textbox", { name: msg("settings.network.public_url") });
  await field.fill("https://media.example.com");
  await expect(notice(page)).toHaveCount(0);

  proxy.away = true;
  await expect(async () => {
    await page.clock.runFor(SILENCE_MS);
    await expect(notice(page)).toBeVisible({ timeout: 500 });
  }).toPass();
  await expect(page.getByText(msg("connection.reconnecting"), { exact: true }).filter({ visible: true })).toBeVisible();
  await expect(field).toHaveValue("https://media.example.com");

  proxy.away = false;
  await page.getByRole("button", { name: msg("connection.lost.retry") }).click();
  await expect(notice(page)).toHaveCount(0);
  // The button is gone, and the focus is not lost with it.
  await expect(page.locator("#main")).toBeFocused();
  await expect(field).toHaveValue("https://media.example.com");
  await expect(page.getByRole("button", { name: msg("common.save_changes") })).toBeVisible();
});

test("a server that answers without its events is not called away", async ({ signedIn: page }) => {
  const proxy = await behindProxy(page);
  proxy.held = true;
  await page.goto(MAIN.overview.path);
  await settled(page);
  if (compact(page)) await page.getByRole("button", { name: msg("layout.menu.open") }).click();
  await expect(async () => {
    await page.clock.runFor(SILENCE_MS);
    await expect(page.getByText(msg("connection.polling", { seconds: "10" })).filter({ visible: true })).toBeVisible({ timeout: 500 });
  }).toPass();
  await expect(notice(page)).toHaveCount(0);
  await expect(page.getByText(msg("connection.reconnecting"), { exact: true })).toHaveCount(0);
});

test("a page that cannot load says so and opens by itself", async ({ signedIn: page }) => {
  const proxy = await behindProxy(page);
  proxy.away = true;
  await page.goto(MAIN.overview.path);
  await expect(page.getByText(msg("connection.unreachable.description"))).toBeVisible();
  proxy.away = false;
  await expect(async () => {
    await page.clock.runFor(2_000);
    await expect(page.getByRole("heading", { level: 1, name: msg("overview.title") })).toBeVisible({ timeout: 500 });
  }).toPass();
});

test("Overview names a check it could not make, and keeps its chart when a refresh fails", async ({ signedIn: page }) => {
  await page.clock.install();
  let failing = ["/api/v1/health/summary"];
  await page.route("**/api/v1/**", (route) =>
    failing.includes(new URL(route.request().url()).pathname)
      ? route.fulfill({ status: 500, json: { error: FAULT } })
      : route.fallback(),
  );
  await page.goto(MAIN.overview.path);
  await settled(page);
  const unknown = page.getByText(msg("overview.attention.unknown.health"), { exact: true });
  await expect(unknown).toBeVisible();
  failing = ["/api/v1/overview"];
  await page.getByRole("listitem").filter({ has: unknown }).getByRole("button", { name: msg("common.try_again") }).click();
  await expect(unknown).toHaveCount(0);
  await expect(page.locator("#main")).toBeFocused();

  // The history loads again every minute. The reason is the server's own text.
  await expect(async () => {
    await page.clock.runFor(61_000);
    await expect(page.getByText(FAULT)).toBeVisible({ timeout: 500 });
  }).toPass();
  await expect(page.getByRole("heading", { name: msg("overview.activity.title") })).toBeVisible();
});

test("a refresh that fails is told also where the last answer had nothing to show", async ({ signedIn: page }) => {
  await page.goto(MAIN.explorer.path);
  await page.getByRole("radio", { name: msg("explorer.view.list"), exact: true }).click();
  const empty = page.getByText(msg("explorer.empty.title"), { exact: true });
  await expect(empty).toBeVisible();
  await failRefresh(page, "/api/v1/files");
  await expect(page.getByText(FAULT)).toBeVisible();
  await expect(empty).toBeVisible();

  // PAR2 repair is off, so Health leaves its section out.
  await page.goto(MAIN.health.path);
  await settled(page);
  const repairs = page.getByRole("heading", { name: msg("par2.jobs.title"), exact: true });
  await expect(repairs).toHaveCount(0);
  await failRefresh(page, "/api/v1/health/par2");
  await expect(repairs).toBeVisible();
  await expect(page.getByText(FAULT)).toBeVisible();

  // Nothing needs attention, but only as far as the page knows.
  await page.goto(MAIN.overview.path);
  await settled(page);
  const unknown = page.getByText(msg("overview.attention.unknown.health"));
  await expect(unknown).toHaveCount(0);
  await failRefresh(page, "/api/v1/health/summary");
  await expect(unknown).toBeVisible();
});

test("the history still follows its filter when the queue above it cannot be read", async ({ signedIn: page }) => {
  const job = (status: Schemas["HistoryJob"]["status"]): Schemas["HistoryJob"] => ({
    id: ID,
    name: `<release-name> ${status}`,
    file_name: "<release-name>",
    status,
    category: "",
    created_at: Date.now() - 60_000,
    total_bytes: 1_000_000,
    download_seconds: 1,
  });
  await page.route((url) => url.pathname === "/api/v1/history", (route) =>
    route.fulfill({ json: [job(new URL(route.request().url()).searchParams.get("status") === "failed" ? "failed" : "completed")] }),
  );
  await page.goto(MAIN.queue.path);
  await expect(page.getByText(job("completed").name)).toBeVisible();
  const restore = await failRefresh(page, "/api/v1/queue");
  await expect(page.getByText(FAULT)).toBeVisible();
  await page.getByRole("combobox", { name: msg("queue.filter.label") }).click();
  await page.getByRole("option", { name: msg("queue.status.failed") }).click();
  await expect(page.getByText(job("failed").name)).toBeVisible();
  await expect(page.getByText(job("completed").name)).toHaveCount(0);

  // The page has one notice for both reads, with both reasons, and its button asks for both.
  const restoreHistory = await failRefresh(page, "/api/v1/history", "so does another one");
  await expect(page.getByText(FAULT)).toHaveCount(1);
  await expect(page.getByText(`${FAULT} · so does another one`, { exact: true })).toBeVisible();
  await restore();
  await restoreHistory();
  await page.getByRole("button", { name: msg("common.try_again") }).click();
  await expect(page.getByText(FAULT)).toHaveCount(0);
  await expect(page.locator("#main")).toBeFocused();
});

// Every section that loads again by itself, and what it reads.
const POLLED: Record<string, string[]> = {
  "/queue": ["queue", "history", "arr/status"],
  "/explorer": ["files"],
  "/health": ["health/action-needed", "health/schedule", "health", "health/par2"],
  "/stats": ["overview", "health/par2/bucket"],
  "/system": ["status", "tracing", "traces", "logs"],
  "/settings/providers": ["providers/status", "provider-usage", "settings"],
  "/settings/arr": ["arr/status"],
  "/settings/library": ["library"],
  "/settings/notifications": ["notifications"],
  "/settings/performance": ["performance"],
  "/settings/database": ["database"],
  "/settings/backups": ["backups", "maintenance"],
  "/settings/maintenance": ["maintenance"],
};

test("every section that loads again by itself says when that failed", async ({ signedIn: page, isMobile }) => {
  test.skip(isMobile, "the desktop project checks the same sections");
  test.setTimeout(120_000);
  for (const [path, reads] of Object.entries(POLLED)) {
    await page.goto(path);
    await settled(page);
    for (const read of reads) {
      const restore = await failRefresh(page, `/api/v1/${read}`);
      await expect(page.getByText(FAULT).first(), `${path} without ${read}`).toBeVisible();
      await restore();
      await readAgain(page, `/api/v1/${read}`, 200);
      await expect(page.getByText(FAULT), `${path} with ${read} again`).toHaveCount(0);
    }
  }
});

test("signing out leaves nothing on screen when the server goes away, and says when it failed", async ({ signedIn: page }) => {
  await page.goto(MAIN.overview.path);
  const overview = page.getByRole("heading", { level: 1, name: msg("overview.title") });
  await expect(overview).toBeVisible();
  const signOut = async () => {
    await openAccountMenu(page);
    await page.getByRole("menuitem", { name: msg("layout.account.sign_out") }).click();
  };
  const at = (path: string) => (url: URL) => url.pathname === path;
  const away = { status: 502, json: { error: FAULT } };

  await page.route(at("/api/v1/auth/logout"), (route) => route.fulfill(away));
  await signOut();
  await expect(page.getByText(msg("layout.account.sign_out_failed"))).toBeVisible();
  await expect(overview).toBeVisible();

  // The session ends, and the next read finds no server.
  await page.unrouteAll();
  await page.reload();
  await expect(overview).toBeVisible();
  await page.route(at("/api/v1/auth"), (route) => route.fulfill(away));
  await signOut();
  await expect(page.getByText(msg("connection.unreachable.description"))).toBeVisible();
  await expect(overview).toHaveCount(0);
});

test("during an outage no rate shows, and a sheet that covers the page notice says it itself", async ({ signedIn: page }) => {
  const proxy = await behindProxy(page);
  const folder: Schemas["FileDetails"] = {
    entry: { item_id: ID, name: "<release-name>", path: "/content/<release-name>", kind: "directory", encrypted: false },
    checks: [],
    links: [],
    has_nzb: false,
  };
  await page.route((url) => url.pathname === `/api/v1/files/${ID}`, (route) => (proxy.away ? route.fallback() : route.fulfill({ json: folder })));
  const outage = async () => {
    proxy.away = true;
    await expect(async () => {
      await page.clock.runFor(SILENCE_MS);
      await expect(notice(page).first()).toBeVisible({ timeout: 500 });
    }).toPass();
  };

  await page.goto(MAIN.overview.path);
  await settled(page);
  const requests = page
    .locator("dl > div")
    .filter({ has: page.getByRole("term").filter({ hasText: msg("overview.now.requests") }) })
    .getByRole("definition");
  await expect(requests.first()).toHaveText("0.0");
  await outage();
  await expect(requests).toHaveText(["–"]);

  proxy.away = false;
  await page.goto(`${MAIN.explorer.path}?item=${ID}`);
  const sheet = page.getByRole("dialog", { name: folder.entry.name });
  await expect(sheet).toBeVisible();
  await expect(notice(page)).toHaveCount(0);
  await outage();
  await expect(sheet.getByText(msg("connection.lost.title"))).toBeVisible();
});
