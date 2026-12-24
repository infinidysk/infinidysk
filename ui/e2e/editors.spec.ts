import { type AddressInfo, createServer } from "node:net";
import type { Page, Route } from "@playwright/test";
import { type Schemas, api, expect, savedSettings, test as base } from "./fixtures";
import { msg } from "./messages";

// The provider and Arr editors keep a draft while the settings change under it. No Usenet provider or Arr is
// involved: entries point at a loopback port that closes every connection.
const test = base.extend<object, { port: number }>({
  port: [
    async ({}, use) => {
      const listener = createServer((socket) => socket.destroy());
      await new Promise<void>((done) => listener.listen(0, "127.0.0.1", done));
      await use((listener.address() as AddressInfo).port);
      await new Promise((done) => listener.close(done));
    },
    { scope: "worker" },
  ],
});

const PATH = "/api/v1/settings";
const ID = "00000000-0000-4000-8000-000000000001";

const provider = (port: number) => ({
  id: ID,
  name: "First",
  enabled: false,
  hostname: "127.0.0.1",
  port,
  tls: false,
  username: "reader",
  password: "placeholder-provider",
  max_connections: 10,
  priority: 0,
});

const editors = {
  providers: {
    key: "providers",
    row: provider,
    elsewhere: { max_connections: 18 },
    edit: (name: string) => msg("providers.row.edit", { name }),
    name: msg("providers.sheet.name"),
    secret: msg("providers.sheet.password"),
    stale: msg("providers.sheet.stale"),
    removed: msg("providers.sheet.removed"),
  },
  arr: {
    key: "arr_instances",
    row: (port: number) => ({ id: ID, name: "First", enabled: false, profile: "sonarr", url: `http://127.0.0.1:${port}`, api_key: "placeholder-arr" }),
    elsewhere: { enabled: true },
    edit: (name: string) => msg("arr.edit", { name }),
    name: msg("arr.sheet.name"),
    secret: msg("arr.sheet.api_key"),
    stale: msg("arr.sheet.stale"),
    removed: msg("arr.sheet.removed"),
  },
} as const;

/** Saves `changes` on the latest revision, like another browser would. */
async function saveElsewhere(page: Page, changes: object) {
  const { revision } = (await api(page).get(PATH)).json<Schemas["SettingsView"]>();
  expect((await api(page).patch(PATH, { data: { revision, changes } })).status).toBe(200);
}

const answerTo = (page: Page, method: "GET" | "PATCH") =>
  page.waitForResponse((r) => new URL(r.url()).pathname === PATH && r.request().method() === method);

/** Reads the settings again the way the page does after a lost connection. The status of that read. */
async function reconnect(page: Page): Promise<number> {
  const read = answerTo(page, "GET");
  await page.context().setOffline(true);
  await page.context().setOffline(false);
  return (await read).status();
}

/** Holds requests of `method` until `release` is called. `sent` resolves once one waits. */
async function hold(page: Page, path: string, method: string) {
  let release!: () => void;
  const released = new Promise<void>((resolve) => { release = resolve; });
  let arrived!: () => void;
  const sent = new Promise<void>((resolve) => { arrived = resolve; });
  await page.route(path, async (route: Route) => {
    if (route.request().method() !== method) return route.fallback();
    arrived();
    await released;
    return route.fallback();
  });
  return { sent, release };
}

for (const slug of ["providers", "arr"] as const) {
  const editor = editors[slug];
  /** Opens the editor on one saved entry and renames it, without saving. */
  const rename = async (page: Page, port: number) => {
    await saveElsewhere(page, { [editor.key]: [editor.row(port)] });
    await page.goto(`/settings/${slug}`);
    await page.getByRole("button", { name: editor.edit("First"), exact: true }).click();
    const sheet = page.getByRole("dialog");
    const name = sheet.getByLabel(editor.name, { exact: true });
    await name.fill("Renamed");
    return { sheet, name, save: sheet.getByRole("button", { name: msg("common.save_changes") }) };
  };

  test(`${slug}: a refused save never overwrites the same entry changed elsewhere`, async ({ signedIn: page, port }) => {
    const { sheet, name, save } = await rename(page, port);
    await saveElsewhere(page, { [editor.key]: [{ ...editor.row(port), ...editor.elsewhere }] });
    const refused = answerTo(page, "PATCH");
    await save.click();
    expect((await refused).status()).toBe(409);
    await expect(sheet.getByRole("alert")).toHaveText(editor.stale);
    await expect(name).toHaveValue("Renamed");
    await expect(name).toBeDisabled();
    await expect(save).toBeHidden();
    expect((await savedSettings(page))[editor.key][0]).toMatchObject({ name: "First", ...editor.elsewhere });
  });

  test(`${slug}: an entry removed elsewhere is not saved back`, async ({ signedIn: page, port }) => {
    const { sheet, name, save } = await rename(page, port);
    await saveElsewhere(page, { [editor.key]: [] });
    expect(await reconnect(page)).toBe(200);
    await expect(sheet.getByRole("alert")).toHaveText(editor.removed);
    await expect(name).toHaveValue("Renamed");
    await expect(save).toBeHidden();
    expect((await savedSettings(page))[editor.key]).toHaveLength(0);
  });

  test(`${slug}: a failed refresh and a change to other settings keep the draft`, async ({ signedIn: page, port }) => {
    const { sheet, name, save } = await rename(page, port);
    const failure = "the settings could not be read"; // Text a server would send, so it is not in the catalog.
    await page.route(PATH, (route) => route.fulfill({ status: 502, json: { error: failure } }));
    expect(await reconnect(page)).toBe(502);
    await expect(sheet.getByText(failure)).toBeVisible();
    await expect(name).toHaveValue("Renamed");
    await page.unroute(PATH);

    // Any change may include a new secret for this entry, which comes back masked, so a typed one needs a second save.
    await saveElsewhere(page, { webdav: { user: "other" } });
    expect(await reconnect(page)).toBe(200);
    await sheet.getByLabel(editor.secret, { exact: true }).fill("placeholder-second");
    await save.click();
    await expect(sheet.getByRole("alert")).toHaveText(msg("settings.conflict.reloaded"));
    await expect(name).toHaveValue("Renamed");
    await save.click();
    await expect(sheet).toBeHidden();
    const saved = await savedSettings(page);
    expect(saved[editor.key][0]?.name).toBe("Renamed");
    expect(saved.webdav.user).toBe("other");
  });

  test(`${slug}: the fields wait while a save runs`, async ({ signedIn: page, port }) => {
    const { sheet, name, save } = await rename(page, port);
    const { sent, release } = await hold(page, PATH, "PATCH");
    await save.click();
    await sent;
    await expect(name).toBeDisabled();
    await expect(sheet.getByRole("switch", { name: msg("common.enabled") })).toBeDisabled();
    release();
    await expect(sheet).toBeHidden();
    expect((await savedSettings(page))[editor.key][0]?.name).toBe("Renamed");
  });
}

test("a provider move made elsewhere stays when an open editor saves", async ({ signedIn: page, port }) => {
  const first = provider(port);
  const second = { ...first, id: "00000000-0000-4000-8000-000000000002", name: "Second" };
  await saveElsewhere(page, { providers: [first, { ...second, priority: 1 }] });
  await page.goto("/settings/providers");
  await page.getByRole("button", { name: msg("providers.row.edit", { name: "Second" }), exact: true }).click();
  const sheet = page.getByRole("dialog");
  await sheet.getByLabel(msg("providers.sheet.name"), { exact: true }).fill("Renamed");
  await saveElsewhere(page, { providers: [first, { ...second, priority: 0 }] });
  expect(await reconnect(page)).toBe(200);
  await sheet.getByRole("button", { name: msg("common.save_changes") }).click();
  await expect(sheet).toBeHidden();
  expect((await savedSettings(page)).providers).toMatchObject([{ name: "First", priority: 0 }, { name: "Renamed", priority: 0 }]);
});

test("a refused new provider keeps its form and can be added again", async ({ signedIn: page, port }) => {
  await page.goto("/settings/providers");
  await page.getByRole("button", { name: msg("providers.add") }).first().click();
  const sheet = page.getByRole("dialog");
  await sheet.getByRole("combobox", { name: msg("providers.sheet.profile") }).click();
  await page.getByRole("option", { name: msg("providers.sheet.custom") }).click();
  const hostname = sheet.getByLabel(msg("providers.sheet.hostname"));
  await hostname.fill("127.0.0.1");
  await sheet.getByLabel(msg("providers.sheet.port")).fill(String(port));
  const name = sheet.getByLabel(msg("providers.sheet.name"), { exact: true });
  await name.fill("Loopback");
  await saveElsewhere(page, { webdav: { user: "other" } });

  // The login check comes first, and the fields wait for it too.
  const { sent, release } = await hold(page, "/api/v1/providers/check", "POST");
  const add = sheet.getByRole("button", { name: msg("providers.sheet.submit_add"), exact: true });
  await name.press("Enter");
  await sent;
  await expect(name).toBeDisabled();
  release();
  await expect(name).toBeFocused();
  const anyway = sheet.getByRole("button", { name: msg("providers.sheet.add_anyway") });
  await anyway.click();
  await expect(sheet.getByText(msg("settings.conflict.reloaded"))).toBeVisible();
  await expect(name).toHaveValue("Loopback");
  await expect(hostname).toHaveValue("127.0.0.1");
  expect((await savedSettings(page)).providers).toHaveLength(0);

  // The refusal must not hide the result of the next login check.
  await add.click();
  await anyway.click();
  await expect(sheet).toBeHidden();
  expect((await savedSettings(page)).providers).toMatchObject([{ name: "Loopback", hostname: "127.0.0.1", port }]);
});
