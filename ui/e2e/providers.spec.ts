import { type AddressInfo, createServer } from "node:net";
import { bytes } from "../src/format";
import { type Schemas, api, expect, openNavigation, savedSettings, test as base } from "./fixtures";
import { msg, msgText } from "./messages";
import { MAIN, SETTINGS, arrived } from "./routes";

// No Usenet provider is involved. The "provider" is a loopback port that closes every
// connection, so the server's own login check fails for a real reason.
const test = base.extend<object, { port: number }>({
  // Taken for the worker's whole life. The server dials a saved provider until it stops,
  // and a port that is free again could by then belong to another test.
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

test("a provider that cannot be reached is refused with the reason, and can still be added", async ({ signedIn: page, port }) => {
  const providers = SETTINGS[0]!;
  // The Overview of a new install leads here.
  await page.goto(MAIN.overview.path);
  const prompt = page.getByRole("link", { name: msg("overview.attention.no_provider") });
  await prompt.press("Enter");
  await arrived(page, providers);
  await expect(page.getByText(msg("providers.empty.title"))).toBeVisible();

  // An empty list shows the button twice. This is the one beside the section's heading.
  const heading = page.getByRole("heading", { level: 2, name: msg("settings.category.providers.title"), exact: true });
  await expect(heading).toBeFocused();
  await page.locator("header").filter({ has: heading }).getByRole("button", { name: msg("providers.add") }).click();
  const sheet = page.getByRole("dialog");
  await sheet.getByRole("combobox", { name: msg("providers.sheet.profile") }).click();
  await page.getByRole("option", { name: msg("providers.sheet.custom") }).click();
  await sheet.getByLabel(msg("providers.sheet.hostname")).fill("127.0.0.1");
  await sheet.getByLabel(msg("providers.sheet.port")).fill(String(port));
  await sheet.getByRole("switch", { name: msg("providers.sheet.tls") }).click();
  await sheet.getByLabel(msg("providers.sheet.name")).fill("Loopback");
  await sheet.getByLabel(msg("providers.sheet.username"), { exact: true }).fill("reader");
  await sheet.getByLabel(msg("providers.sheet.password"), { exact: true }).fill("placeholder-provider");

  const checked = page.waitForResponse((answer) => new URL(answer.url()).pathname === "/api/v1/providers/check");
  await sheet.getByRole("button", { name: msg("providers.sheet.submit_add") }).click();
  const answer = await checked;
  // 200: the server dialled the port. A provider it refuses without a connection is a 400, also with a reason.
  expect(answer.status()).toBe(200);
  const check = (await answer.json()) as Schemas["ProviderCheck"];
  // The server writes the reason, so the test takes it from the answer and not from the catalog.
  expect(check.error, "the check answers with a reason").toBeTruthy();
  await expect(sheet.getByRole("alert")).toContainText(msgText("providers.sheet.login_failed", { error: check.error }));
  expect((await savedSettings(page)).providers).toHaveLength(0);

  await sheet.getByRole("button", { name: msg("providers.sheet.add_anyway") }).click();
  await expect(sheet).toBeHidden();
  const saved = (await savedSettings(page)).providers;
  expect(saved).toHaveLength(1);
  // The password comes back masked: the server never returns a secret.
  expect(saved[0]).toMatchObject({ name: "Loopback", hostname: "127.0.0.1", port, tls: false, username: "reader", password: "********" });

  // No reload: Overview shows what the save returned.
  await openNavigation(page);
  await page.getByRole("navigation", { name: msg("layout.main_nav") }).getByRole("link", { name: msg("layout.nav.overview"), exact: true }).click();
  await arrived(page, MAIN.overview);
  await expect(prompt).toHaveCount(0);
});

test("a speed test needs a budget and consent for the preview it submits", async ({ signedIn: page, port }) => {
  const id = "00000000-0000-4000-8000-000000000001";
  const provider = {
    id,
    name: "Loopback",
    hostname: "127.0.0.1",
    port,
    enabled: false,
    tls: false,
    username: "reader",
    password: "placeholder-provider",
  };
  const settings = await api(page).get("/api/v1/settings");
  expect(settings.status).toBe(200);
  const saved = await api(page).patch("/api/v1/settings", {
    data: { revision: settings.json<Schemas["SettingsView"]>().revision, changes: { providers: [provider] } },
  });
  expect(saved.status).toBe(200);

  // The preview can be newer than the settings page. After the 409 only its revision changes.
  const first = "00000000-0000-4000-8000-000000000002";
  const next = "00000000-0000-4000-8000-000000000003";
  const starts: unknown[] = [];
  let releaseRefresh!: () => void;
  const refresh = new Promise<void>((resolve) => { releaseRefresh = resolve; });
  const stale = "the settings changed after this preview was read; read it again"; // Server text.
  await page.route("/api/v1/provider-tests", async (route) => {
    if (starts.length) await refresh;
    const preview: Schemas["SpeedTestPreview"] = {
      revision: starts.length ? next : first,
      remaining_quota_bytes: 200_000_000,
      block_consent_required: true,
      limit_mb_per_s: 50,
      in_flight_bytes: 53_276_800,
      depth: 4,
      tested_connections: 10,
      route: "direct",
    };
    return route.fulfill({ json: { job: null, speeds: {}, previews: { [id]: preview } } satisfies Schemas["TestStatus"] });
  });
  await page.route("/api/v1/providers/*/speed-test", (route) => {
    const request = route.request();
    starts.push({ method: request.method(), path: new URL(request.url()).pathname, body: request.postDataJSON() });
    return route.fulfill({ status: 409, json: { error: stale } });
  });

  await page.goto(SETTINGS[0]!.path);
  await page.getByRole("button", { name: msg("providers.row.speed_test", { name: provider.name }) }).click();
  const dialog = page.getByRole("dialog");
  const budget = dialog.getByLabel(msg("providers.test.budget"), { exact: true });
  const block = dialog.getByRole("checkbox", { name: msg("providers.test.allow_block") });
  const ignore = dialog.getByRole("checkbox", { name: msg("providers.test.ignore_limit") });
  const start = dialog.getByRole("button", { name: msg("providers.test.start_speed") });
  await expect(dialog.getByText(bytes(200_000_000), { exact: true })).toBeVisible();
  await expect(block).not.toBeChecked();
  await expect(ignore).not.toBeChecked();

  // Leave out each required input in turn.
  await block.check();
  await start.click();
  await expect(dialog.getByText(msg("providers.test.budget_invalid"))).toBeVisible();
  await block.uncheck();
  await budget.fill("100");
  await expect(dialog.getByText(msg("providers.test.budget_at_most", { count: 100_000_000 }))).toBeVisible();
  await expect(dialog.getByText(msg("providers.test.allow_block_required"))).toBeVisible();
  await start.click();
  expect(starts).toHaveLength(0);

  await block.check();
  await ignore.check();
  await start.click();
  await expect(dialog.getByRole("alert")).toHaveText(stale);
  expect(starts).toEqual([
    {
      method: "POST",
      path: `/api/v1/providers/${id}/speed-test`,
      body: { budget_bytes: 100_000_000, allow_block: true, ignore_download_limit: true, revision: first },
    },
  ]);

  // The rejection leaves the draft intact. Only the new revision invalidates these choices.
  await expect(budget).toHaveValue("100");
  await expect(block).toBeChecked();
  await expect(ignore).toBeChecked();
  releaseRefresh();
  await expect(budget).toHaveValue("");
  await expect(block).not.toBeChecked();
  await expect(ignore).not.toBeChecked();
});
