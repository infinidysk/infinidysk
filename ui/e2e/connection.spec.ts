// What the page says when the server is away, and what it must not lose meanwhile.

import type { Page } from "@playwright/test";
import { api, compact, expect, settled, test } from "./fixtures";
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
      ? route.fulfill({ status: 500, json: { error: "the fixture fails" } })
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
    await expect(page.getByText("the fixture fails")).toBeVisible({ timeout: 500 });
  }).toPass();
  await expect(page.getByRole("heading", { name: msg("overview.activity.title") })).toBeVisible();
});
