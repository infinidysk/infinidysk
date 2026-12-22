import type { Page } from "@playwright/test";
import { api, expect, savedSettings, type Schemas, test } from "./fixtures";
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

/** Holds every settings save at the server's door until `release` is called. */
async function holdSaves(page: Page): Promise<() => void> {
  let release!: () => void;
  const released = new Promise<void>((resolve) => { release = resolve; });
  await page.route("/api/v1/settings", async (route) => {
    if (route.request().method() === "PATCH") await released;
    return route.fallback();
  });
  return release;
}

// `DEFAULT_USER` puts the old value back, which must not look like an untouched field.
for (const later of ["second", DEFAULT_USER]) {
  test(`changing a field to "${later}" while a save runs keeps that edit unsaved`, async ({ signedIn: page }) => {
    const release = await holdSaves(page);
    await page.goto("/settings/webdav");
    const password = page.getByLabel(msg("settings.webdav.password"), { exact: true });
    const save = page.getByRole("button", { name: msg("settings.save.save") });
    await webdavUser(page).fill("first");
    // With the old value back, nothing on the page differs from the loaded settings.
    if (later !== DEFAULT_USER) await password.fill("placeholder-webdav");
    await save.click();
    await expect(page.getByRole("button", { name: msg("settings.save.saving") })).toBeDisabled();
    await webdavUser(page).fill(later);
    await expect(page.getByRole("button", { name: msg("settings.save.saving") })).toBeDisabled();
    release();

    await expect(page.getByText(msg("settings.save.done"))).toBeVisible();
    await expect(page.getByText(msg("settings.save.unsaved"))).toBeVisible();
    await expect(webdavUser(page)).toHaveValue(later);
    // The stored password comes back masked, which the field shows as empty.
    await expect(password).toHaveValue("");
    expect((await savedSettings(page)).webdav.user).toBe("first");

    await save.click();
    await expect(page.getByText(msg("settings.save.unsaved"))).toBeHidden();
    expect((await savedSettings(page)).webdav.user).toBe(later);
  });
}

test("a cleared number blocks the save, and a typed 0 is saved", async ({ signedIn: page }) => {
  await page.goto("/settings/imports");
  const days = page.getByLabel(msg("settings.imports.retention"), { exact: true });
  const save = page.getByRole("button", { name: msg("settings.save.save") });
  const before = (await savedSettings(page)).queue.nzb_retention_days;
  expect(before).toBeGreaterThan(0);
  await expect(days).toHaveValue(String(before));

  await days.fill("");
  await expect(days).toHaveValue("");
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeVisible();
  await save.click();
  await expect(days).toBeFocused();
  await expect(save).toBeEnabled();
  expect((await savedSettings(page)).queue.nzb_retention_days).toBe(before);

  await page.getByRole("button", { name: msg("settings.save.discard") }).click();
  await expect(days).toHaveValue(String(before));

  await days.fill("0");
  await save.click();
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeHidden();
  await expect(days).toHaveValue("0");
  expect((await savedSettings(page)).queue.nzb_retention_days).toBe(0);
});

test("the keyboard removes a category, except when the environment sets them", async ({ signedIn: page }) => {
  // A spec cannot give the server a variable, so the answer says the categories are locked.
  let locked: string[] = [];
  await page.route("/api/v1/settings", async (route) => {
    const view = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
    return route.fulfill({ json: { ...view, locked } });
  });
  const [name] = (await savedSettings(page)).sab.categories;
  const remove = page.getByRole("button", { name: msg("settings.sab.categories_remove", { name }), exact: true });

  await page.goto("/settings/download-client");
  await remove.press("Enter");
  await expect(remove).toBeHidden();
  await page.getByRole("button", { name: msg("settings.save.discard") }).click();
  await expect(remove).toBeEnabled();

  locked = ["sab.categories"];
  await page.reload();
  await expect(remove).toBeDisabled();
});
