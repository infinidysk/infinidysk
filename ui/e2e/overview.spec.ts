import type { Page } from "@playwright/test";
import { type Schemas, api, expect, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN, arrived } from "./routes";

const SETTINGS_API = "/api/v1/settings";
const prompt = (page: Page) => page.getByRole("link", { name: msg("overview.attention.no_provider") });

/** Opens Overview and waits until the page has the answer that decides on the prompt. */
async function openOverview(page: Page, status: number): Promise<void> {
  const answered = page.waitForResponse((answer) => new URL(answer.url()).pathname === SETTINGS_API);
  await page.goto(MAIN.overview.path);
  const answer = await answered;
  expect(answer.status()).toBe(status);
  await answer.finished();
  await arrived(page, MAIN.overview);
}

test("Overview asks for a provider only when the settings hold none", async ({ signedIn: page }) => {
  await openOverview(page, 200);
  await expect(prompt(page)).toHaveCount(1);

  // Unread settings do not say that there is no provider.
  await page.route((url) => url.pathname === SETTINGS_API, (route) => route.fulfill({ status: 500, json: { error: "unavailable" } }));
  await openOverview(page, 500);
  await expect(prompt(page)).toHaveCount(0);
  await page.unrouteAll();

  // A provider someone turned off is still set up.
  const { revision } = (await api(page).get(SETTINGS_API)).json<Schemas["SettingsView"]>();
  const login = { username: "reader", password: "placeholder-provider" };
  const provider = { id: "00000000-0000-4000-8000-000000000001", name: "Loopback", hostname: "127.0.0.1", port: 1, enabled: false, tls: false, ...login };
  const saved = await api(page).patch(SETTINGS_API, { data: { revision, changes: { providers: [provider] } } });
  expect(saved.status).toBe(200);
  await openOverview(page, 200);
  await expect(prompt(page)).toHaveCount(0);
});
