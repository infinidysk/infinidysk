import type { Page } from "@playwright/test";
import { api, expect, openNavigation, savedSettings, type Schemas, test } from "./fixtures";
import { msg, msgText } from "./messages";
import { arrived, MAIN } from "./routes";

// The WebDAV user name a fresh install has. The server sets it, so it is not in the catalog.
const DEFAULT_USER = "admin";

const webdavUser = (page: Page) => page.getByLabel(msg("settings.webdav.user"), { exact: true });

test("file manager deletes need an advanced opt-in and a restart", async ({ signedIn: page }) => {
  await page.goto("/settings/webdav");
  const advanced = page.getByRole("button", { name: msg("common.advanced_settings") });
  const allow = page.getByRole("switch", { name: msg("settings.webdav.client_delete") });
  const save = page.getByRole("button", { name: msg("settings.save.save") });
  await expect(advanced).toHaveAttribute("aria-expanded", "false");
  await expect(allow).toBeHidden();
  await advanced.click();
  await expect(allow).not.toBeChecked();
  await expect(allow).toHaveAccessibleDescription(msg("settings.webdav.client_delete_hint"));
  await page.getByRole("button", { name: msg("settings.webdav.client_delete_how") }).click();
  await expect(page.getByText(msg("settings.webdav.client_delete_limits"))).toBeVisible();
  await allow.click();
  await save.click();
  const restart = page.getByRole("alertdialog", { name: msg("settings.restart.title") });
  await restart.getByRole("button", { name: msg("common.cancel") }).click();
  expect((await savedSettings(page)).webdav.client_delete).toBe(true);

  await page.reload();
  await expect(allow).toBeChecked();
  await page.getByRole("button", { name: msg("common.reset_default") }).click();
  await expect(allow).not.toBeChecked();
  await save.click();
  await expect(save).toBeHidden();
  await expect(page.getByText(msg("settings.restart.banner"))).toBeHidden();
  expect((await savedSettings(page)).webdav.client_delete).toBe(false);
});

test("a saved setting survives a reload and is what the server holds", async ({ signedIn: page }) => {
  await page.goto("/settings/webdav");
  await expect(webdavUser(page)).toHaveValue(DEFAULT_USER);

  await webdavUser(page).fill("media-server");
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeVisible();
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(page.getByText(msg("settings.save.done"))).toBeVisible();
  await expect(page.getByRole("button", { name: msg("settings.save.save") })).toBeHidden();
  // The Save button is gone, so focus must be somewhere the keyboard can go on from.
  await expect(page.getByRole("heading", { name: msg("settings.category.webdav.title"), exact: true })).toBeFocused();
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

test("a stored key survives being typed over and emptied", async ({ signedIn: page }) => {
  // The server makes a new key for an empty one, which would lock every Arr out.
  const stored = async () => (await api(page).get("/api/v1/settings/keys/sab.api_key")).json<{ value: string }>().value;
  const before = await stored();
  expect(before).toBeTruthy();
  await page.goto("/settings/download-client");
  const key = page.getByLabel(msg("settings.sab.api_key"), { exact: true });
  await key.fill("placeholder-typed");
  await expect(page.getByText(msg("settings.secret.replaces"))).toBeVisible();
  await key.fill("");
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeHidden();

  // Another edit on the page saves without touching the key.
  const [name] = (await savedSettings(page)).sab.categories;
  await page.getByRole("button", { name: msg("settings.sab.categories_remove", { name }), exact: true }).click();
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(page.getByText(msg("settings.save.done"))).toBeVisible();
  expect(await stored()).toBe(before);
});

test("a password field that appears does not hide a change made elsewhere", async ({ signedIn: page }) => {
  await page.goto("/settings/webdav");
  await webdavUser(page).fill("mine");
  const { revision } = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
  const changes = { webdav: { user: "elsewhere" } };
  expect((await api(page).patch("/api/v1/settings", { data: { revision, changes } })).status).toBe(200);

  await page.getByRole("switch", { name: msg("settings.webdav.rclone_notify") }).click();
  await expect(page.getByLabel(msg("settings.webdav.rc_password"), { exact: true })).toBeVisible();
  await page.getByLabel(msg("settings.webdav.rc_url"), { exact: true }).fill("http://127.0.0.1:5572");
  expect((await savedSettings(page)).webdav.user).toBe("elsewhere");
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(page.getByText(msg("settings.conflict.reloaded"))).toBeVisible();
  await expect(webdavUser(page)).toHaveValue("mine");
  expect((await savedSettings(page)).webdav.user).toBe("elsewhere");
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

test("an erased edit keeps the key that replaced a cleared one", async ({ signedIn: page }) => {
  const { revision } = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
  const changes = { sab: { unread_api_key: "placeholder-old" } };
  expect((await api(page).patch("/api/v1/settings", { data: { revision, changes } })).status).toBe(200);
  const release = await holdSaves(page);
  await page.goto("/settings/download-client");
  const key = page.getByLabel(msg("settings.sab.unread_key"), { exact: true });
  const save = page.getByRole("button", { name: msg("settings.save.save") });
  await page.getByRole("button", { name: msg("settings.sab.clear_key") }).click();
  await key.fill("placeholder-new");
  await save.click();
  await expect(page.getByRole("button", { name: msg("settings.save.saving") })).toBeVisible();
  // Typed while the save runs, so the field must wait.
  await key.press("End");
  await page.keyboard.type("-more");
  release();
  await expect(page.getByText(msg("settings.save.done"))).toBeVisible();

  await key.fill("placeholder-later");
  await key.fill("");
  const [name] = (await savedSettings(page)).sab.categories;
  await page.getByRole("button", { name: msg("settings.sab.categories_remove", { name }), exact: true }).click();
  await save.click();
  await expect.poll(async () => (await savedSettings(page)).sab.categories).not.toContain(name);
  const stored = await api(page).get("/api/v1/settings/keys/sab.unread_api_key");
  expect(stored.json<{ value: string }>().value).toBe("placeholder-new");
});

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

/** Lets saves reach the server, but answers each with a 502 once `release` is called. With `reads` off, reads fail too. */
async function loseReplies(page: Page, network: { reads: boolean }) {
  let release!: () => void;
  const released = new Promise<void>((resolve) => { release = resolve; });
  let stored!: (view: Schemas["SettingsView"]) => void;
  const saved = new Promise<Schemas["SettingsView"]>((resolve) => { stored = resolve; });
  // Text a server would send, so it is not in the catalog.
  const lost = { status: 502, json: { error: "the reply was lost" } };
  await page.route("/api/v1/settings", async (route) => {
    if (route.request().method() !== "PATCH") return network.reads ? route.fallback() : route.fulfill(lost);
    const answer = await api(page).patch("/api/v1/settings", { data: route.request().postDataJSON() });
    expect(answer.status).toBe(200);
    stored(answer.json());
    await released;
    return route.fulfill(lost);
  });
  return { saved, release, error: page.getByRole("alert").filter({ hasText: lost.json.error }) };
}

test("the old value typed back stays unsaved when a stored save loses its reply", async ({ signedIn: page }) => {
  const { saved, release, error } = await loseReplies(page, { reads: true });
  await page.goto("/settings/webdav");
  const save = page.getByRole("button", { name: msg("settings.save.save") });
  await webdavUser(page).fill("first");
  await save.click();
  await saved;
  await webdavUser(page).fill(DEFAULT_USER);
  release();

  await expect(error).toBeVisible();
  await expect(webdavUser(page)).toHaveValue(DEFAULT_USER);
  await expect(page.getByRole("button", { name: msg("settings.save.discard") })).toBeEnabled();
  expect((await savedSettings(page)).webdav.user).toBe("first");

  await page.unroute("/api/v1/settings");
  await save.click();
  await expect(page.getByText(msg("settings.save.done"))).toBeVisible();
  expect((await savedSettings(page)).webdav.user).toBe(DEFAULT_USER);
});

for (const action of ["save", "discard"] as const) {
  test(`${action} works when a stored save loses its reply and the settings cannot be read`, async ({ signedIn: page }) => {
    const network = { reads: true };
    const { saved, release, error } = await loseReplies(page, network);
    await page.goto("/settings/webdav");
    const save = page.getByRole("button", { name: msg("settings.save.save") });
    await webdavUser(page).fill("first");
    await save.click();
    await saved;
    await webdavUser(page).fill(DEFAULT_USER);
    network.reads = false;
    release();
    await expect(error).toBeVisible();
    await expect(webdavUser(page)).toHaveValue(DEFAULT_USER);

    await page.unroute("/api/v1/settings");
    if (action === "discard") {
      await page.getByRole("button", { name: msg("settings.save.discard") }).click();
      await expect(webdavUser(page)).toHaveValue("first");
      await expect(page.getByText(msg("settings.save.unsaved"))).toBeHidden();
      return;
    }
    // The page still has the old revision, so the server refuses this save and the page reads what it holds.
    await save.click();
    await expect(page.getByText(msg("settings.conflict.reloaded"))).toBeVisible();
    await expect(webdavUser(page)).toHaveValue(DEFAULT_USER);
    await save.click();
    await expect(page.getByText(msg("settings.save.done"))).toBeVisible();
    expect((await savedSettings(page)).webdav.user).toBe(DEFAULT_USER);
  });
}

test("a stored save that loses its reply can be dismissed when nothing is left to save", async ({ signedIn: page }) => {
  const { release, error } = await loseReplies(page, { reads: true });
  release();
  await page.goto("/settings/webdav");
  await webdavUser(page).fill("first");
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(error).toBeVisible();
  await expect(page.getByRole("button", { name: msg("settings.save.save") })).toBeDisabled();
  await page.getByRole("button", { name: msg("settings.save.discard") }).click();
  await expect(error).toBeHidden();
  await expect(webdavUser(page)).toHaveValue("first");
});

test("a maintenance job waits after Discard until the settings are read", async ({ signedIn: page }) => {
  const network = { reads: true };
  const { saved, release, error } = await loseReplies(page, network);
  await page.goto("/settings/maintenance");
  const days = page.getByRole("combobox", { name: msg("maintenance.unread.days"), exact: true });
  const waits = page.getByText(msg("maintenance.job.save_first_to_run"));
  const listed = msg("duration.days", { count: 30 });
  await expect(days).toContainText(listed);
  await expect(waits).toBeHidden();
  await unreadDays(page, 200);
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await saved;
  await chooseDuration(page, msg("maintenance.unread.days"), listed);
  network.reads = false;
  release();
  await expect(error).toBeVisible();

  const discard = page.getByRole("button", { name: msg("settings.save.discard") });
  const failedRead = page.waitForResponse((r) => r.url().endsWith("/api/v1/settings") && r.request().method() === "GET");
  await discard.click();
  expect((await failedRead).status()).toBe(502);
  await expect(discard).toBeHidden();
  await expect(days).toContainText(listed);
  await expect(waits).toBeVisible();

  // Discarding a new edit reads the settings again.
  network.reads = true;
  await unreadDays(page, 300);
  await discard.click();
  await expect(customDays(page, msg("maintenance.unread.days"))).toHaveValue("200");
  await expect(waits).toBeHidden();
});

/** Picks from a list of durations: a listed answer, or "Custom…", which opens a number. */
async function chooseDuration(page: Page, label: string, answer: string) {
  await page.getByRole("combobox", { name: label, exact: true }).click();
  await page.getByRole("option", { name: answer }).click();
}
/** The number of days beside a list that shows "Custom…". Its name starts with the setting's, because a page can show two. */
const customDays = (page: Page, label: string) =>
  page.getByRole("spinbutton", { name: `${label} ${msg("duration.custom_days")}`, exact: true });
const unreadDays = (page: Page, days: number) =>
  chooseDuration(page, msg("maintenance.unread.days"), msg("duration.custom")).then(() =>
    customDays(page, msg("maintenance.unread.days")).fill(String(days)),
  );

async function openOverview(page: Page) {
  await openNavigation(page);
  await page.getByRole("navigation", { name: msg("layout.main_nav") }).getByRole("link", { name: msg("layout.nav.overview"), exact: true }).click();
}

/** Goes back from the Overview inside the app, so Settings starts again on the cached settings. The status of the read it starts with. */
async function backToSettings(page: Page): Promise<number> {
  // The address changes before the page does, and Settings must be gone first.
  await arrived(page, MAIN.overview);
  const read = page.waitForResponse((r) => r.url().endsWith("/api/v1/settings") && r.request().method() === "GET");
  await page.goBack();
  return (await read).status();
}

test("a maintenance job still waits after leaving the page until the settings are read", async ({ signedIn: page }) => {
  const network = { reads: true };
  const { release, error } = await loseReplies(page, network);
  release();
  await page.goto("/settings/maintenance");
  const days = page.getByRole("combobox", { name: msg("maintenance.unread.days"), exact: true });
  const waits = page.getByText(msg("maintenance.job.save_first_to_run"));
  const listed = msg("duration.days", { count: 30 });
  await expect(days).toContainText(listed);
  network.reads = false;
  await unreadDays(page, 200);
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(error).toBeVisible();
  const discard = page.getByRole("button", { name: msg("settings.save.discard") });
  await discard.click();
  await expect(discard).toBeHidden();

  await openOverview(page);
  expect(await backToSettings(page)).toBe(502);
  await expect(days).toContainText(listed);
  await expect(waits).toBeVisible();

  network.reads = true;
  await page.goForward();
  expect(await backToSettings(page)).toBe(200);
  await expect(customDays(page, msg("maintenance.unread.days"))).toHaveValue("200");
  await expect(waits).toBeHidden();
});

/** Saves 200 days, which the server stores, then leaves the page and comes back while the reply is still on its way. */
async function returnDuringSave(page: Page, saved: Promise<unknown>) {
  await page.goto("/settings/maintenance");
  const days = customDays(page, msg("maintenance.unread.days"));
  const waits = page.getByText(msg("maintenance.job.save_first_to_run"));
  await unreadDays(page, 200);
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await saved;

  await openOverview(page);
  await page.getByRole("alertdialog").getByRole("button", { name: msg("common.discard.confirm") }).click();
  expect(await backToSettings(page)).toBe(200);
  await expect(days).toHaveValue("200");
  await expect(waits).toBeVisible();
  return { days, waits };
}

test("a maintenance job waits for a save that still runs after leaving the page", async ({ signedIn: page }) => {
  const { saved, release } = await loseReplies(page, { reads: true });
  const { days, waits } = await returnDuringSave(page, saved);
  // The read after the lost reply tells what the server stored, so nothing is left to wait for.
  release();
  await expect(waits).toBeHidden();
  await expect(days).toHaveValue("200");
});

test("a maintenance job waits for an earlier save after a later one is stored", async ({ signedIn: page }) => {
  const { saved, release } = await loseReplies(page, { reads: true });
  const { days, waits } = await returnDuringSave(page, saved);
  // From here on, saves get their reply. The first one still waits for its own.
  await page.route("/api/v1/settings", (route) => (route.request().method() === "PATCH" ? route.continue() : route.fallback()));
  await days.fill("300");
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(page.getByText(msg("settings.save.done"))).toBeVisible();
  await expect(waits).toBeVisible();

  release();
  await expect(waits).toBeHidden();
  await expect(days).toHaveValue("300");
});

test("a late read for an earlier save does not settle a later one", async ({ signedIn: page }) => {
  const { saved, release, error } = await loseReplies(page, { reads: true });
  const { days, waits } = await returnDuringSave(page, saved);
  // The read after the first lost reply sees the settings from before the second save, but arrives after it failed.
  let answer!: () => void;
  const held = new Promise<void>((resolve) => { answer = resolve; });
  let asked!: () => void;
  const reading = new Promise<void>((resolve) => { asked = resolve; });
  let first = true;
  await page.route("/api/v1/settings", async (route) => {
    if (route.request().method() === "PATCH") return route.fallback();
    if (!first) return route.fulfill({ status: 502, json: { error: "the read failed" } });
    first = false;
    const view = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
    asked();
    await held;
    return route.fulfill({ json: view });
  });
  release();
  await reading;
  await days.fill("300");
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(error).toBeVisible();

  const late = page.waitForResponse((r) => r.url().endsWith("/api/v1/settings") && r.request().method() === "GET");
  answer();
  expect((await late).status()).toBe(200);
  await page.getByRole("button", { name: msg("settings.save.discard") }).click();
  await expect(days).toHaveValue("200");
  await expect(waits).toBeVisible();
});

test("a stored save that loses its reply refreshes what depends on it", async ({ signedIn: page }) => {
  const { release, error } = await loseReplies(page, { reads: true });
  release();
  await page.goto("/settings/webdav");
  await webdavUser(page).fill("first");
  const auth = page.waitForResponse((r) => r.url().endsWith("/api/v1/auth"));
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(error).toBeVisible();
  await auth;
});

test("a save that loses its reply does not hide what someone else changed after it", async ({ signedIn: page }) => {
  const { saved, release, error } = await loseReplies(page, { reads: true });
  await page.goto("/settings/webdav");
  const save = page.getByRole("button", { name: msg("settings.save.save") });
  await webdavUser(page).fill("first");
  await save.click();
  const { revision } = await saved;
  const changes = { queue: { nzb_retention_days: 3 } };
  expect((await api(page).patch("/api/v1/settings", { data: { revision, changes } })).status).toBe(200);
  await webdavUser(page).fill("second");
  release();
  await expect(error).toBeVisible();

  await page.unroute("/api/v1/settings");
  await save.click();
  await expect(page.getByText(msg("settings.conflict.reloaded"))).toBeVisible();
  await expect(webdavUser(page)).toHaveValue("second");
  expect((await savedSettings(page)).webdav.user).toBe("first");
});

test("a cleared number blocks the save, and a typed 0 is saved", async ({ signedIn: page }) => {
  await page.goto("/settings/imports");
  const advanced = page.getByRole("button", { name: msg("common.advanced_settings") });
  await advanced.click();
  const unused = msg("settings.imports.retention");
  const list = page.getByRole("combobox", { name: unused, exact: true });
  const days = customDays(page, unused);
  const save = page.getByRole("button", { name: msg("settings.save.save") });
  const before = (await savedSettings(page)).queue.nzb_retention_days;
  expect(before).toBeGreaterThan(0);
  const listed = msg("duration.days", { count: before });
  await expect(list).toContainText(listed);

  await chooseDuration(page, unused, msg("duration.custom"));
  await days.fill("");
  await advanced.click();
  await expect(advanced).toHaveAttribute("aria-expanded", "true");
  await expect(days).toHaveValue("");
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeVisible();
  await save.click();
  await expect(days).toBeFocused();
  await expect(save).toBeEnabled();
  expect((await savedSettings(page)).queue.nzb_retention_days).toBe(before);

  await page.getByRole("button", { name: msg("settings.save.discard") }).click();
  await expect(days).toHaveCount(0);
  await expect(list).toContainText(listed);

  await chooseDuration(page, unused, msg("duration.custom"));
  await days.fill("0");
  // The list has a name for it, and the number stays for someone who is not done typing.
  await expect(list).toContainText(msg("settings.imports.retention_none"));
  await expect(days).toBeFocused();
  await save.click();
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeHidden();
  await expect(days).toHaveValue("0");
  expect((await savedSettings(page)).queue.nzb_retention_days).toBe(0);
  await chooseDuration(page, unused, msg("settings.imports.retention_none"));
  await expect(days).toHaveCount(0);
  await page.reload();
  await expect(list).toContainText(msg("settings.imports.retention_none"));
  await expect(days).toHaveCount(0);
});

test("the NZB user agent can be saved and reset", async ({ signedIn: page }) => {
  await page.goto("/settings/imports");
  const advanced = page.getByRole("button", { name: msg("common.advanced_settings") });
  const agent = page.getByRole("combobox", { name: msg("settings.imports.user_agent") });
  const save = page.getByRole("button", { name: msg("settings.save.save") });
  await advanced.click();
  await expect(agent).toHaveAccessibleDescription(msg("settings.imports.user_agent_hint"));
  expect((await savedSettings(page)).queue.nzb_user_agent).toBe("sabnzbd");
  await agent.click();
  // Product names stay the same in every language.
  await page.getByRole("option", { name: "infinidysk", exact: true }).click();
  await save.click();
  await expect(save).toBeHidden();
  expect((await savedSettings(page)).queue.nzb_user_agent).toBe("infinidysk");

  await page.reload();
  await expect(agent).toHaveText("infinidysk");
  await page.getByRole("button", { name: msg("common.reset_default") }).click();
  await save.click();
  await expect(save).toBeHidden();
  expect((await savedSettings(page)).queue.nzb_user_agent).toBe("sabnzbd");
});

test("completed history survives reload and a shorter reset needs confirmation", async ({ signedIn: page }) => {
  await page.goto("/settings/imports");
  const advanced = page.getByRole("button", { name: msg("common.advanced_settings") });
  const history = msg("settings.imports.history");
  const days = page.getByRole("combobox", { name: history, exact: true });
  const never = msg("settings.imports.history_never");
  const thirty = msg("duration.days", { count: 30 });
  const save = page.getByRole("button", { name: msg("settings.save.save") });
  await expect(advanced).toHaveAttribute("aria-expanded", "false");
  await advanced.click();
  await expect(days).toContainText(thirty);
  await expect(days).toContainText(msg("duration.default"));
  await chooseDuration(page, history, never);
  await expect(page.getByText(msgText("settings.imports.history_unlimited"))).toBeVisible();
  await save.click();
  await expect(save).toBeHidden();
  expect((await savedSettings(page)).queue.history_retention_days).toBeNull();

  await page.reload();
  await expect(days).toContainText(never);
  await advanced.click();
  await expect(advanced).toContainText(msg("common.advanced_changed", { count: 1 }));
  await advanced.click();
  // "Custom…" opens a number, ready to type in. An empty one is not saved, and the page goes to it.
  await chooseDuration(page, history, msg("duration.custom"));
  await expect(customDays(page, history)).toBeFocused();
  await customDays(page, history).clear();
  await save.click();
  await expect(customDays(page, history)).toBeFocused();
  await page.getByRole("button", { name: msg("settings.save.discard") }).click();
  await expect(customDays(page, history)).toHaveCount(0);
  await expect(days).toContainText(never);
  await page.getByRole("button", { name: msg("common.reset_default") }).click();
  await expect(days).toContainText(thirty);
  await save.click();
  const confirm = page.getByRole("alertdialog", { name: msg("settings.imports.shorten_title") });
  await confirm.getByRole("button", { name: msg("common.cancel") }).click();
  expect((await savedSettings(page)).queue.history_retention_days).toBeNull();
  await chooseDuration(page, history, msg("duration.custom"));
  await customDays(page, history).fill("45");
  await save.click();
  await expect(confirm).toContainText(msg("settings.imports.shorten_message", { count: 45 }));
  await confirm.getByRole("button", { name: msg("settings.imports.shorten_confirm") }).click();
  await expect(save).toBeHidden();
  // The save can end before the dialog has closed, and Save is gone by then.
  await expect(page.getByRole("heading", { name: msg("settings.category.imports.title"), exact: true, level: 2 })).toBeFocused();
  expect((await savedSettings(page)).queue.history_retention_days).toBe(45);
  // A number that is not in the list comes back as the number.
  await page.reload();
  await expect(customDays(page, history)).toHaveValue("45");
});

test("a refused save opens Advanced settings and moves to the field", async ({ signedIn: page }) => {
  const path = "queue.history_retention_days";
  await page.route("/api/v1/settings", (route) =>
    route.request().method() === "PATCH" ? route.fulfill({ status: 400, json: { error: "refused by the test", path } }) : route.fallback(),
  );
  await page.goto("/settings/imports");
  const advanced = page.getByRole("button", { name: msg("common.advanced_settings") });
  await expect(advanced).toHaveAccessibleDescription(msg("settings.imports.advanced"));
  await page.getByRole("switch", { name: msg("settings.imports.clear_stuck"), exact: true }).click();
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(advanced).toHaveAttribute("aria-expanded", "true");
  await expect(page.getByRole("combobox", { name: msg("settings.imports.history"), exact: true })).toBeFocused();
});

test("the save bar never covers the focused control", async ({ signedIn: page }) => {
  await page.goto("/settings/imports");
  await page.getByRole("button", { name: msg("common.advanced_settings") }).click();
  const first = page.getByRole("switch", { name: msg("settings.imports.clear_stuck"), exact: true });
  const last = page.getByRole("combobox", { name: msg("settings.imports.retention"), exact: true });
  const bar = page.getByRole("button", { name: msg("settings.save.discard") });
  /** How far the focused control reaches into the bar, which is the parent of its buttons. */
  const covered = () =>
    bar.evaluate((el) => document.activeElement!.getBoundingClientRect().bottom - el.parentElement!.getBoundingClientRect().top);

  // The bar appears where the edited control is.
  await first.evaluate((el) => el.scrollIntoView({ block: "end" }));
  await first.press("Space");
  await expect.poll(covered).toBeLessThanOrEqual(0);

  while (!(await last.evaluate((el) => el === document.activeElement))) {
    await page.keyboard.press("Tab");
    expect(await covered()).toBeLessThanOrEqual(0);
  }
});

test("a preset keeps the disk cache and values set by the environment", async ({ signedIn: page }) => {
  // A spec cannot give the server a variable, so the answer says this value is locked.
  await page.route("/api/v1/settings", async (route) => {
    if (route.request().method() !== "GET") return route.fallback();
    const view = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
    view.settings.performance.read_ahead_mb = 100;
    return route.fulfill({ json: { ...view, locked: ["performance.read_ahead_mb"] } });
  });
  await page.goto("/settings/performance");
  const cache = page.getByRole("switch", { name: msg("performance.disk_cache.label"), exact: true });
  const size = page.getByRole("spinbutton", { name: msg("performance.disk_cache.size"), exact: true });
  const preset = page.getByRole("radio", { name: msg("performance.preset.max_playback") });
  const reset = page.getByRole("button", { name: msg("performance.reset_to.max_playback") });
  await cache.click();
  await size.press("End");
  for (let i = 0; i < 2; i++) await size.press("Backspace");
  await expect(size).toHaveValue("");
  await size.pressSequentially("50");
  await preset.click();
  await expect(cache).toBeChecked();
  await expect(size).toHaveValue("50");
  await expect(page.getByRole("slider", { name: msg("performance.read_ahead.label") })).toHaveAttribute("aria-valuetext", "100 MB");

  // Only a value the user can change offers the reset.
  await expect(reset).toBeHidden();
  await page.getByRole("switch", { name: msg("performance.memory_cache.label"), exact: true }).click();
  await reset.click();
  await expect(preset).toBeFocused();
  await expect(cache).toBeChecked();
});

test("turning the disk cache off keeps the size a running save stores", async ({ signedIn: page }) => {
  const release = await holdSaves(page);
  await page.goto("/settings/performance");
  const cache = page.getByRole("switch", { name: msg("performance.disk_cache.label"), exact: true });
  const save = page.getByRole("button", { name: msg("settings.save.save") });
  await cache.click();
  await page.getByRole("spinbutton", { name: msg("performance.disk_cache.size"), exact: true }).fill("50");
  await save.click();
  await expect(page.getByRole("button", { name: msg("settings.save.saving") })).toBeVisible();
  // It would put back the size from before the save.
  await expect(cache).toBeDisabled();
  await cache.press("Space");
  await expect(cache).toBeChecked();
  release();
  await expect(save).toBeHidden();
  await cache.click();
  await save.click();
  await expect(save).toBeHidden();
  expect((await savedSettings(page)).performance).toMatchObject({ disk_cache_enabled: null, disk_cache_gb: 50 });
});

test("the disk cache switch says why it waits after a save with an unknown end", async ({ signedIn: page }) => {
  const network = { reads: true };
  const { saved, release, error } = await loseReplies(page, network);
  await page.goto("/settings/performance");
  const cache = page.getByRole("switch", { name: msg("performance.disk_cache.label"), exact: true });
  const size = page.getByRole("spinbutton", { name: msg("performance.disk_cache.size"), exact: true });
  await cache.click();
  await size.fill("50");
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await saved;
  network.reads = false;
  release();
  await expect(error).toBeVisible();
  await expect(cache).toBeDisabled();
  await expect(cache).toHaveAccessibleDescription(msg("performance.disk_cache.unconfirmed"));
  await cache.press("Space");
  await expect(cache).toBeFocused();
  await expect(cache).toBeChecked();

  await page.unroute("/api/v1/settings");
  await page.getByRole("button", { name: msg("settings.save.discard") }).click();
  await expect(size).toHaveValue("50");
  await expect(cache).toHaveAccessibleDescription(msg("performance.disk_cache.hint"));
  await cache.click();
  await expect(cache).not.toBeChecked();
});

/** Fingers on a touch screen, each given as its position. A finger left out of `move` lifts. */
async function fingers(page: Page) {
  const devtools = await page.context().newCDPSession(page);
  const send = (type: "touchStart" | "touchMove" | "touchEnd" | "touchCancel") => (...points: [number, number][]) =>
    devtools.send("Input.dispatchTouchEvent", { type, touchPoints: points.map(([x, y], id) => ({ x, y, id })) });
  return { down: send("touchStart"), move: send("touchMove"), up: send("touchEnd"), cancel: send("touchCancel") };
}

test("a second finger on a slider changes nothing", async ({ signedIn: page, hasTouch }) => {
  test.skip(!hasTouch, "needs a touch screen");
  await page.goto("/settings/performance");
  await page.getByRole("button", { name: msg("common.advanced_settings") }).click();
  const slider = page.getByRole("slider", { name: msg("performance.advanced.fuse_background") });
  await slider.scrollIntoViewIfNeeded();
  const box = (await slider.boundingBox())!;
  const y = box.y + box.height / 2;
  const [first, second] = [box.x - 60, box.x - 120];
  const touch = await fingers(page);
  await touch.down([first, y]);
  await touch.down([first, y], [second, y]);
  await touch.move([first, y], [second - 40, y]);
  // The second finger lifts. The first one still only scrolls.
  await touch.move([first, y]);
  for (let i = 1; i <= 10; i++) await touch.move([first + i, y + i * 12]);
  await touch.up();
  await expect(slider).toHaveAttribute("aria-valuetext", "256");
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeHidden();
});

test("a slider drag the browser cancels goes back to its value after a save", async ({ signedIn: page, hasTouch }) => {
  test.skip(!hasTouch, "needs a touch screen");
  // Not a round size, so it is a stop only while it is the saved value.
  const { revision } = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
  const changes = { performance: { fuse_max_background: 384 } };
  expect((await api(page).patch("/api/v1/settings", { data: { revision, changes } })).status).toBe(200);
  const release = await holdSaves(page);
  await page.goto("/settings/performance");
  const slider = page.getByRole("slider", { name: msg("performance.advanced.fuse_background") });
  await expect(slider).toHaveAttribute("aria-valuetext", "384");
  await slider.press("ArrowRight");
  await expect(slider).toHaveAttribute("aria-valuetext", "400");
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(page.getByRole("button", { name: msg("settings.save.saving") })).toBeVisible();
  const stops = (await slider.getAttribute("aria-valuemax"))!;

  await slider.scrollIntoViewIfNeeded();
  const box = (await slider.boundingBox())!;
  const [x, y] = [box.x - 60, box.y + box.height / 2];
  const touch = await fingers(page);
  await touch.down([x, y]);
  for (let i = 1; i <= 4; i++) await touch.move([x - i * 10, y]);
  await expect(slider).not.toHaveAttribute("aria-valuetext", "400");
  release();
  await expect(slider).not.toHaveAttribute("aria-valuemax", stops);
  await touch.cancel();
  await expect(slider).toHaveAttribute("aria-valuetext", "400");
});

test("a swipe on a slider scrolls the page and leaves the value", async ({ signedIn: page, hasTouch }) => {
  test.skip(!hasTouch, "needs a touch screen");
  await page.goto("/settings/performance");
  await page.getByRole("button", { name: msg("common.advanced_settings") }).click();
  // Its default, 256, is not one of the round sizes the slider stops at.
  const slider = page.getByRole("slider", { name: msg("performance.advanced.fuse_background") });
  await expect(slider).toHaveAttribute("aria-valuetext", "256");
  const touch = await fingers(page);
  /** Moves a finger to each of these offsets in turn, ten steps each. */
  const swipe = async (...offsets: [number, number][]) => {
    const box = (await slider.boundingBox())!;
    // Left of the thumb, on the track, where a touch would move the value.
    const [x, y] = [box.x - 60, box.y + box.height / 2];
    await touch.down([x, y]);
    let from: [number, number] = [0, 0];
    for (const to of offsets) {
      for (let i = 1; i <= 10; i++) {
        const [dx, dy] = [0, 1].map((axis) => from[axis]! + ((to[axis]! - from[axis]!) * i) / 10) as [number, number];
        await touch.move([x + dx, y + dy]);
      }
      from = to;
    }
    await touch.up();
  };
  // A sideways drag sets where it ends, not where it starts.
  await slider.scrollIntoViewIfNeeded();
  await swipe([300, 0]);
  await expect(slider).toHaveAttribute("aria-valuenow", (await slider.getAttribute("aria-valuemax"))!);
  await page.getByRole("button", { name: msg("settings.save.discard") }).click();
  await expect(slider).toHaveAttribute("aria-valuetext", "256");

  // A swipe starts a little sideways, as a thumb does. It comes last, because the page goes on scrolling after it.
  await slider.scrollIntoViewIfNeeded();
  const top = await page.evaluate(() => scrollY);
  await swipe([10, 0], [10, 120]);
  await expect.poll(() => page.evaluate(() => scrollY)).toBeLessThan(top);
  await expect(slider).toHaveAttribute("aria-valuetext", "256");
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeHidden();
});

test("a PAR2 link opens Advanced settings without enabling repair", async ({ signedIn: page }) => {
  await page.goto("/settings/health#health-par2");
  const repair = page.getByRole("switch", { name: msg("settings.health.par2"), exact: true });
  await expect(repair).toBeFocused();
  await expect(repair).not.toBeChecked();
});

test("the storage experiment reveals bucket settings even with PAR2 repair off", async ({ signedIn: page }) => {
  await page.goto("/settings/health#health-par2");
  const link = page.getByText(msgText("settings.health.par2_storage")).getByRole("link");
  const store = page.getByRole("switch", { name: msg("settings.par2_bucket.store") });
  await expect(link).toBeVisible();
  await expect(store).toBeHidden();
  await link.click();
  // The server supplies the experiment title.
  await page.getByRole("switch", { name: "Keep PAR2 repairs in S3-compatible storage" }).click();
  await page.getByRole("button", { name: msg("settings.save.save") }).click();
  await expect(page.getByRole("alertdialog", { name: msg("settings.restart.title") })).toBeVisible();

  await page.goto("/settings/health");
  const advanced = page.getByRole("button", { name: msg("common.advanced_settings") });
  await expect(advanced).toHaveAttribute("aria-expanded", "false");
  // The experiment is on, so only the restart is missing.
  await expect(page.getByText(msg("par2.bucket.detail.experiment_restart"))).toBeVisible();
  await advanced.press("Tab");
  await expect(store).toBeFocused();
  await expect(store).not.toBeChecked();
  await store.click();
  await expect(page.getByText(msgText("settings.par2_bucket.store_needs_par2"))).toBeVisible();
  await store.click();
  await expect(page.getByLabel(msg("settings.par2_bucket.endpoint"), { exact: true })).toBeVisible();
  await advanced.click();
  await expect(page.getByRole("switch", { name: msg("settings.health.par2"), exact: true })).toBeVisible();
  await expect(link).toBeHidden();
  expect((await savedSettings(page)).health.par2_repair).toBe(false);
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

test("on a narrow phone, the environment badge stays off the value beside it", async ({ signedIn: page }) => {
  // German has the longest text for the badge, and "every article" is the longest value.
  await page.addInitScript(() => localStorage.setItem("language", "de"));
  await page.route("/api/v1/settings", async (route) => {
    const view = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
    view.settings.health.check_percent = 100;
    return route.fulfill({ json: { ...view, locked: ["health.check_percent"] } });
  });
  await page.setViewportSize({ width: 320, height: 800 });
  await page.goto("/settings/health");
  await expect(page.locator("html")).toHaveAttribute("lang", "de");
  // The group is open, since the value is not the default.
  const label = page.locator('label[for="health-percent"]');
  await expect(label).toBeVisible();
  const badge = (await label.locator("[data-slot=badge]").boundingBox())!;
  const value = (await label.locator("xpath=following-sibling::span").boundingBox())!;
  expect(badge.x + badge.width).toBeLessThanOrEqual(value.x);
});
