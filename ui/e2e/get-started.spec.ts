// The steps a new install shows on Overview. The test server starts with no provider, no Arr and no mount.

import { type Page, expect } from "@playwright/test";
import { type Schemas, api, settled, test } from "./fixtures";
import { msg, msgText } from "./messages";
import { MAIN } from "./routes";

const list = (page: Page) => page.getByRole("region", { name: msg("get_started.title") });

/** Loads the page and waits for the answers the list needs. Until they are in, it does not show either way. */
async function answered(page: Page, load: () => Promise<unknown>) {
  const answers = ["status", "arr/status"].map((path) => page.waitForResponse(`**/api/v1/${path}`).then((answer) => answer.finished()));
  await load();
  await Promise.all(answers);
  await settled(page);
}

test("a new install lists its first steps, ticks one that is done elsewhere, and can hide them", async ({ signedIn: page }) => {
  await page.goto(MAIN.overview.path);
  await expect(list(page).getByText(msg("get_started.done", { done: 0, total: 4 }))).toBeVisible();
  // Without the built-in mount there is no step for it.
  await expect(list(page).getByRole("listitem")).toHaveCount(4);
  const add = list(page).getByRole("link", { name: msg("get_started.provider.action") });
  await expect(add).toHaveAttribute("href", "/settings/providers");
  // Another browser adds a provider. Nothing listens at its address, and nothing has to.
  const { revision } = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
  const provider = { id: "00000000-0000-4000-8000-000000000001", name: "Example provider", enabled: true, hostname: "127.0.0.1", port: 1, tls: false };
  const login = { username: "reader", password: "placeholder-provider", max_connections: 1, priority: 0 };
  const saved = await api(page).patch("/api/v1/settings", { data: { revision, changes: { providers: [{ ...provider, ...login }] } } });
  expect(saved.status).toBe(200);
  await expect(list(page).getByText(provider.name)).toBeVisible();
  await expect(list(page).getByText(msg("get_started.done", { done: 1, total: 4 }))).toBeVisible();
  await expect(add).toHaveCount(0);

  await list(page).getByRole("button", { name: msg("get_started.dismiss") }).click();
  await expect(list(page)).toHaveCount(0);
  await expect(page.locator("#main")).toBeFocused();
  await answered(page, () => page.reload());
  await expect(list(page)).toHaveCount(0);
});

test("a download client of an Arr counts only when it is this installation", async ({ signedIn: page }) => {
  let answer: Partial<Schemas["ArrInstanceStatus"]> = {};
  const client = (binding: Schemas["ArrBinding"]) => ({ checked_at_ms: Date.now(), clients: [{ name: "SABnzbd", binding, categories: [] }] });
  await page.route("**/api/v1/arr/status", (route) => {
    const arr = { id: "00000000-0000-4000-8000-000000000001", name: "Example Arr", clients: [], torrent_clients: [], queue_issues: [], warnings: [], ...answer };
    return route.fulfill({ json: { categories: [], instances: [arr] } satisfies Schemas["ArrStatus"] });
  });
  const action = list(page).getByRole("link", { name: msg("get_started.client.action") });
  const unconfirmed = list(page).getByText(msgText("get_started.client.unconfirmed", { names: "Example Arr" }));
  // The Arr is there, but it does not answer, or it hides the key of its client.
  for (answer of [{ error: "connection refused" }, client("unverified")]) {
    await page.goto(MAIN.overview.path);
    await expect(list(page).getByText(msg("get_started.done", { done: 1, total: 4 }))).toBeVisible();
    await expect(unconfirmed).toBeVisible();
  }
  // It has a client, but of another installation.
  answer = client("other");
  await page.reload();
  await expect(action).toBeVisible();
  await expect(unconfirmed).toHaveCount(0);
  answer = client("verified");
  await page.reload();
  await expect(list(page).getByText(msg("get_started.done", { done: 2, total: 4 }))).toBeVisible();
  await expect(action).toHaveCount(0);
});

test("a library that has files does not ask to get started", async ({ signedIn: page }) => {
  const history = (await api(page).get("/api/v1/overview?window=24h")).json<Schemas["Overview"]>();
  history.catalogue.files = 3;
  await page.route("**/api/v1/overview?*", (route) => route.fulfill({ json: history }));
  await answered(page, () => page.goto(MAIN.overview.path));
  await expect(page.getByRole("heading", { name: msg("overview.activity.title") })).toBeVisible();
  await expect(list(page)).toHaveCount(0);
});

test("a check that failed is not shown as a step that is left to do", async ({ signedIn: page }) => {
  let failing = true;
  await page.route("**/api/v1/arr/status", (route) => (failing ? route.fulfill({ status: 500, json: { error: "no answer" } }) : route.fallback()));
  await answered(page, () => page.goto(MAIN.overview.path));
  const unknown = page.getByText(msg("overview.attention.unknown.arrs"), { exact: true });
  await expect(unknown).toBeVisible();
  await expect(page.getByRole("heading", { name: msg("overview.activity.title") })).toBeVisible();
  await expect(list(page)).toHaveCount(0);

  failing = false;
  await page.getByRole("listitem").filter({ has: unknown }).getByRole("button", { name: msg("common.try_again") }).click();
  await expect(list(page)).toBeVisible();
});
