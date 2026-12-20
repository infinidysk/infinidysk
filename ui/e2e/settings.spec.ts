import type { Page } from "@playwright/test";
import { expect, savedSettings, test } from "./fixtures";
import { msg } from "./messages";

// The WebDAV user name a fresh install has. The server sets it, so it is not in the catalog.
const DEFAULT_USER = "admin";

const webdavUser = (page: Page) => page.getByLabel(msg("settings.webdav.user"), { exact: true });

test("a saved setting survives a reload and is what the server holds", async ({ signedIn: page }) => {
  await page.goto("/settings/webdav");
  await expect(webdavUser(page)).toHaveValue(DEFAULT_USER);

  await webdavUser(page).fill("media-server");
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeVisible();
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(page.getByText(msg("settings.save.done"))).toBeVisible();
  await expect(page.getByRole("button", { name: msg("settings.save.save") })).toBeHidden();
  expect((await savedSettings(page)).webdav.user).toBe("media-server");

  await page.reload();
  await expect(webdavUser(page)).toHaveValue("media-server");
});

test("discarding an edit puts the saved value back and saves nothing", async ({ signedIn: page }) => {
  await page.goto("/settings/webdav");
  await expect(webdavUser(page)).toHaveValue(DEFAULT_USER);
  await webdavUser(page).fill("someone-else");
  await page.getByRole("button", { name: msg("settings.save.discard") }).click();
  await expect(webdavUser(page)).toHaveValue(DEFAULT_USER);
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeHidden();
  expect((await savedSettings(page)).webdav.user).toBe(DEFAULT_USER);
});
