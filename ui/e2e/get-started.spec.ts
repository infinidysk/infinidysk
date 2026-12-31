// The steps a new install shows on Overview. The test server starts with no provider, no Arr and no mount.

import { type Page, expect } from "@playwright/test";
import { type Schemas, api, settled, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN } from "./routes";

const list = (page: Page) => page.getByRole("region", { name: msg("get_started.title") });

test("a new install lists what is left to set up and leads to the next step", async ({ signedIn: page }) => {
  await page.goto(MAIN.overview.path);
  await settled(page);
  // Without the built-in mount there is no step for it.
  await expect(list(page).getByRole("listitem")).toHaveCount(4);
  await expect(list(page).getByText(msg("get_started.done", { done: 0, total: 4 }))).toBeVisible();
  await list(page).getByRole("link", { name: msg("get_started.provider.action") }).click();
  await expect(page).toHaveURL("/settings/providers");
});

test("a step that is done says with what, and the steps can be hidden", async ({ signedIn: page }) => {
  const view = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
  view.settings.providers = [{ name: "Example provider" } as Schemas["Provider"]];
  await page.route("**/api/v1/settings", (route) => route.fulfill({ json: view }));
  await page.goto(MAIN.overview.path);
  await expect(list(page).getByText("Example provider")).toBeVisible();
  await expect(list(page).getByText(msg("get_started.done", { done: 1, total: 4 }))).toBeVisible();
  await expect(list(page).getByRole("link", { name: msg("get_started.provider.action") })).toHaveCount(0);

  await list(page).getByRole("button", { name: msg("get_started.dismiss") }).click();
  await expect(list(page)).toHaveCount(0);
  await expect(page.locator("#main")).toBeFocused();
  await page.reload();
  await settled(page);
  await expect(list(page)).toHaveCount(0);
});

test("a download client of an Arr counts only when it is this installation", async ({ signedIn: page }) => {
  let binding: Schemas["ArrBinding"] = "other";
  await page.route("**/api/v1/arr/status", (route) => {
    const arr = { id: "00000000-0000-4000-8000-000000000001", name: "Example Arr", clients: [{ name: "SABnzbd", binding, categories: [] }], queue_issues: [], warnings: [] };
    return route.fulfill({ json: { categories: [], instances: [arr] } satisfies Schemas["ArrStatus"] });
  });
  await page.goto(MAIN.overview.path);
  const step = list(page).getByRole("listitem").filter({ hasText: msg("get_started.client.title") });
  await expect(step.getByRole("link")).toBeVisible();
  binding = "verified";
  await page.reload();
  await expect(step).toContainText("Example Arr");
  await expect(step.getByRole("link")).toHaveCount(0);
});

test("a library that has files does not ask to get started", async ({ signedIn: page }) => {
  const history = (await api(page).get("/api/v1/overview?window=24h")).json<Schemas["Overview"]>();
  history.catalogue.files = 3;
  await page.route("**/api/v1/overview?*", (route) => route.fulfill({ json: history }));
  await page.goto(MAIN.overview.path);
  await settled(page);
  await expect(page.getByRole("heading", { name: msg("overview.activity.title") })).toBeVisible();
  await expect(list(page)).toHaveCount(0);
});

test("a check that failed is not shown as a step that is left to do", async ({ signedIn: page }) => {
  let failing = true;
  await page.route("**/api/v1/arr/status", (route) => (failing ? route.fulfill({ status: 500, json: { error: "no answer" } }) : route.fallback()));
  await page.goto(MAIN.overview.path);
  await settled(page);
  const unknown = page.getByText(msg("overview.attention.unknown.arrs"), { exact: true });
  await expect(unknown).toBeVisible();
  await expect(page.getByRole("heading", { name: msg("overview.activity.title") })).toBeVisible();
  await expect(list(page)).toHaveCount(0);

  failing = false;
  await page.getByRole("listitem").filter({ has: unknown }).getByRole("button", { name: msg("common.try_again") }).click();
  await expect(list(page)).toBeVisible();
});
