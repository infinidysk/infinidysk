import type { Locator, Page, Request } from "@playwright/test";
import { TOKENS } from "./debrid";
import { type Schemas, addMagnet, api, expect, savedSettings, test } from "./fixtures";
import { msg } from "./messages";
import { arrived, MAIN, SETTINGS } from "./routes";

// Accounts at the simulated TorBox and Real-Debrid. No real service is reached.
test.use({ debrid: true });

const DEBRID = SETTINGS.find((route) => route.path === "/settings/debrid")!;
const CLIENTS = SETTINGS.find((route) => route.path === "/settings/download-client")!;

const accounts = async (page: Page) => (await api(page).get("/api/v1/debrid/accounts")).json<Schemas["DebridAccountView"][]>();
const logins = async (page: Page) => (await savedSettings(page)).torrents.clients;

/** Saves settings through the API, like another browser would. */
async function store(page: Page, changes: object) {
  const { revision } = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
  const answer = await api(page).patch("/api/v1/settings", { data: { revision, changes } });
  expect(answer.status).toBe(200);
  return answer.json<Schemas["SettingsView"]>().settings;
}

const account = (n: number, service: Schemas["DebridService"], name: string) => ({
  id: `00000000-0000-4000-8000-00000000000${n}`,
  name,
  service,
  token: TOKENS[service],
});

const section = (page: Page) => page.locator("header").filter({ has: page.getByRole("heading", { level: 2, name: msg(DEBRID.section!), exact: true }) });
/** The button that starts a sign-in. */
const signIn = (sheet: Locator, service: string) => sheet.getByRole("button", { name: msg("debrid.sign_in.button", { service }) });
const row = (page: Page, name: string) => page.getByRole("main").getByRole("listitem").filter({ hasText: name });

test("an account is tested, added, renamed and removed, and its token never comes back", async ({ signedIn: page }) => {
  await page.goto(DEBRID.path);
  await arrived(page, DEBRID);
  await expect(page.getByText(msg("debrid.empty.title"))).toBeVisible();
  await section(page).getByRole("button", { name: msg("debrid.add") }).click();
  const sheet = page.getByRole("dialog", { name: msg("debrid.sheet.title_add") });
  await expect(sheet.getByRole("link", { name: msg("debrid.sheet.token_page", { service: "TorBox" }) })).toHaveAttribute("href", "https://torbox.app/settings");
  const token = sheet.getByLabel(msg("debrid.sheet.token"), { exact: true });

  // The service rejects it: the sheet stays open and says why.
  await token.fill("placeholder-wrong");
  await sheet.getByRole("button", { name: msg("common.test_connection") }).click();
  // The server writes the reason.
  await expect(sheet.getByRole("alert")).toContainText("TorBox rejected this token");
  await sheet.getByRole("button", { name: msg("debrid.sheet.submit_add") }).click();
  await expect(sheet.getByRole("alert").filter({ hasText: "TorBox rejected this token" })).toHaveCount(2);
  expect((await savedSettings(page)).debrid.accounts).toEqual([]);

  await token.fill(TOKENS.torbox);
  await sheet.getByRole("button", { name: msg("common.test_connection") }).click();
  await expect(sheet.getByRole("status").filter({ hasText: msg("debrid.sheet.token_works") })).toBeVisible();
  await sheet.getByRole("button", { name: msg("debrid.sheet.submit_add") }).click();
  await expect(sheet).toBeHidden();
  await expect(row(page, "TorBox").getByText(msg("debrid.state.ready"))).toBeVisible();
  // Without a name it is called what its service is called.
  const [saved] = (await savedSettings(page)).debrid.accounts;
  expect(saved).toMatchObject({ name: "TorBox", service: "torbox", token: "********", enabled: true });

  // The next step: a login for each Arr.
  await expect(page.getByRole("paragraph").getByRole("link", { name: msg("settings.category.download_client.title") })).toHaveAttribute("href", "/settings/download-client#torrent-clients");

  await row(page, "TorBox").getByRole("button", { name: msg("debrid.edit", { name: "TorBox" }) }).click();
  const edit = page.getByRole("dialog", { name: msg("debrid.sheet.title_edit", { name: "TorBox" }) });
  await expect(edit.getByLabel(msg("debrid.sheet.token"), { exact: true })).toHaveValue("");
  await edit.getByLabel(msg("debrid.sheet.name"), { exact: true }).fill("Main account");
  await edit.getByRole("button", { name: msg("common.save_changes") }).click();
  await expect(edit).toBeHidden();
  await expect(row(page, "Main account").getByText(msg("debrid.state.ready"))).toBeVisible();

  await row(page, "Main account").getByRole("button", { name: msg("debrid.remove.label", { name: "Main account" }) }).click();
  const confirm = page.getByRole("alertdialog", { name: msg("debrid.remove.title", { name: "Main account" }) });
  await expect(confirm).toContainText(msg("debrid.remove.no_files"));
  await expect(confirm).toContainText(msg("debrid.remove.kept", { service: "TorBox" }));
  await confirm.getByRole("button", { name: msg("common.remove") }).click();
  await expect(page.getByText(msg("debrid.empty.title"))).toBeVisible();
  expect((await savedSettings(page)).debrid.accounts).toEqual([]);
});

/** Starts a sign-in and confirms its code, as a person does on the service's website. `stays`: the sheet does, and waits for a save. */
async function confirmed(page: Page, sheet: Locator, service: string, confirm: (code: string) => Promise<unknown>, stays = true) {
  const answer = page.waitForResponse((response) => response.url().endsWith("/debrid/sign-ins"));
  await signIn(sheet, service).click();
  const { code } = (await (await answer).json()) as Schemas["DebridSignIn"];
  await expect(sheet.getByText(code, { exact: true })).toBeVisible();
  // Saving now would lose the sign-in.
  const save = sheet.locator("button[type=submit], button:not([type])").last();
  await expect(save).toBeDisabled();
  await confirm(code);
  if (!stays) return;
  // The page asks every five seconds.
  await expect(sheet.getByText(msg("debrid.sign_in.done"))).toBeVisible({ timeout: 10_000 });
  await expect(save).toBeEnabled();
}

test("an account is added by confirming a code at the service, and signs in again later", async ({ signedIn: page, simulator }) => {
  test.slow();
  await page.goto(DEBRID.path);
  for (const [name, service] of [
    ["TorBox", "torbox"],
    ["Real-Debrid", "real-debrid"],
  ] as const) {
    await section(page).getByRole("button", { name: msg("debrid.add") }).click();
    const sheet = page.getByRole("dialog", { name: msg("debrid.sheet.title_add") });
    await sheet.getByLabel(msg("debrid.sheet.service")).click();
    await page.getByRole("option", { name }).click();

    // Cancel takes the code back, and the focus moves along.
    await signIn(sheet, name).click();
    const open = sheet.getByRole("link", { name: msg("debrid.sign_in.open", { service: name }) });
    await expect(open).toBeFocused();
    await expect(open).toHaveAttribute("href", /^https:\/\/(real-debrid\.com|torbox\.app)\//);
    await expect(sheet.getByText(msg("debrid.sign_in.name"))).toHaveCount(service === "real-debrid" ? 1 : 0);
    await sheet.getByRole("button", { name: msg("common.cancel") }).first().click();
    await expect(signIn(sheet, name)).toBeFocused();

    await confirmed(page, sheet, name, (code) => simulator.run(service, { confirm_code: code }));
    // The test starts by itself.
    await expect(sheet.getByText(msg("debrid.sheet.token_works"))).toBeVisible();
    await sheet.getByRole("button", { name: msg("debrid.sheet.submit_add") }).click();
    await expect(sheet).toBeHidden();
    await expect(row(page, name).getByText(msg("debrid.state.ready"))).toBeVisible();
  }
  expect((await savedSettings(page)).debrid.accounts.map((a) => a.token)).toEqual(["********", "********"]);

  // The person takes the permission back at Real-Debrid.
  await simulator.run("real-debrid", "withdraw_sign_ins");
  const { id } = (await accounts(page)).find((a) => a.service === "real_debrid")!;
  expect((await api(page).post(`/api/v1/debrid/accounts/${id}/reconnect`)).status).toBe(409);
  await row(page, "Real-Debrid").getByRole("button", { name: msg("debrid.sign_in.again") }).click();
  const sheet = page.getByRole("dialog", { name: msg("debrid.sheet.title_edit", { name: "Real-Debrid" }) });
  // Nothing else was changed, so it saves and closes by itself.
  await confirmed(page, sheet, "Real-Debrid", (code) => simulator.run("real-debrid", { confirm_code: code }), false);
  await expect(sheet).toBeHidden({ timeout: 10_000 });
  await expect(row(page, "Real-Debrid").getByText(msg("debrid.state.ready"))).toBeVisible();

  // With another edit it waits for the person.
  await row(page, "Real-Debrid").getByRole("button", { name: msg("debrid.edit", { name: "Real-Debrid" }) }).click();
  await sheet.getByLabel(msg("debrid.sheet.name"), { exact: true }).fill("Other name");
  await confirmed(page, sheet, "Real-Debrid", (code) => simulator.run("real-debrid", { confirm_code: code }));
  await expect(sheet.getByText(msg("debrid.sheet.token_works"))).toBeVisible();
  await sheet.getByRole("button", { name: msg("common.save_changes") }).click();
  await expect(sheet).toBeHidden();
  await expect(row(page, "Other name").getByText(msg("debrid.state.ready"))).toBeVisible();
});

test("a code that has ended can be started again", async ({ signedIn: page, simulator }) => {
  await page.goto(DEBRID.path);
  await section(page).getByRole("button", { name: msg("debrid.add") }).click();
  const sheet = page.getByRole("dialog", { name: msg("debrid.sheet.title_add") });
  await signIn(sheet, "TorBox").click();
  await expect(sheet.getByRole("link", { name: msg("debrid.sign_in.open", { service: "TorBox" }) })).toBeVisible();
  await simulator.run("torbox", { advance: 601 });
  // The server writes the reason.
  await expect(sheet.getByRole("alert")).toContainText("This code has ended", { timeout: 10_000 });
  await confirmed(page, sheet, "TorBox", (code) => simulator.run("torbox", { confirm_code: code }));
  await expect(sheet.getByRole("alert")).toHaveCount(0);
  // Another token takes the place of the sign-in.
  const token = sheet.getByLabel(msg("debrid.sheet.token"), { exact: true });
  const given = await token.inputValue();
  await token.fill("placeholder-wrong");
  await expect(signIn(sheet, "TorBox")).toBeVisible();

  // What one service gave is never sent to the other.
  await token.fill(given);
  await expect(sheet.getByText(msg("debrid.sign_in.done"))).toBeVisible();
  const isSent = (request: Request) => request.url().endsWith("/debrid/test") && request.postDataJSON().service === "real_debrid";
  const sent = page.waitForRequest(isSent, { timeout: 2_000 }).catch(() => null);
  await sheet.getByLabel(msg("debrid.sheet.service")).click();
  await page.getByRole("option", { name: "Real-Debrid" }).click();
  await expect(signIn(sheet, "Real-Debrid")).toBeVisible();
  await expect(token).toHaveValue("");
  expect(await sent).toBeNull();
});

test("the first steps know a debrid account, and speak of torrents when there is no Usenet", async ({ signedIn: page }) => {
  await page.goto(MAIN.overview.path);
  const steps = page.getByRole("region", { name: msg("get_started.title") });
  const debrid = steps.locator(`a[href="${DEBRID.path}"]`);
  await expect(debrid).toBeVisible();
  await expect(steps.getByText(msg("get_started.client.why"))).toBeVisible();
  await store(page, { debrid: { accounts: [account(1, "torbox", "Example account")] } });
  await page.reload();
  await expect(steps.getByText("Example account")).toBeVisible();
  await expect(steps.getByText(msg("get_started.done", { done: 1, total: 4 }))).toBeVisible();
  await expect(debrid).toHaveCount(0);
  await expect(steps.getByText(msg("get_started.provider.title_debrid"))).toBeVisible();
  await expect(steps.getByText(msg("get_started.client.why_torrents"))).toBeVisible();
  await expect(steps.getByRole("link", { name: msg("get_started.import.action") })).toHaveAttribute("href", "/queue/torrents");
});

test("a rejected token asks to sign in again or for a new one, and Reconnect brings a plan back", async ({ signedIn: page, simulator }) => {
  await store(page, { debrid: { accounts: [account(1, "torbox", "TorBox")] } });
  await page.goto(DEBRID.path);
  await simulator.run("torbox", "revoke_token");
  // Nothing noticed yet: only a look at the account does.
  const { id } = (await accounts(page))[0]!;
  expect((await api(page).post(`/api/v1/debrid/accounts/${id}/reconnect`)).status).toBe(409);
  await expect(row(page, "TorBox").getByText(msg("debrid.state.unauthorized"))).toBeVisible();
  const { reason } = (await accounts(page))[0]!;
  await expect(row(page, "TorBox").getByText(reason!)).toBeVisible();

  // The same token would only be rejected again.
  const reconnect = row(page, "TorBox").getByRole("button", { name: msg("debrid.reconnect") });
  await expect(reconnect).toHaveCount(0);
  await simulator.run("torbox", { log_in: { token: "placeholder-new-token", user_id: 1 } });
  await row(page, "TorBox").getByRole("button", { name: msg("debrid.sign_in.again") }).click();
  const sheet = page.getByRole("dialog", { name: msg("debrid.sheet.title_edit", { name: "TorBox" }) });
  await expect(signIn(sheet, "TorBox")).toBeFocused();
  await sheet.getByLabel(msg("debrid.sheet.token"), { exact: true }).fill("placeholder-new-token");
  await sheet.getByRole("button", { name: msg("common.save_changes") }).click();
  await expect(sheet).toBeHidden();
  await expect(row(page, "TorBox").getByText(msg("debrid.state.ready"))).toBeVisible();

  // Only a request for a torrent tells that the plan gives no access.
  const pack = await simulator.pack({ name: "placeholder-pack", files: [{ path: "one.mkv", size: 1_000_000 }] });
  await simulator.run("torbox", { subscribed: false });
  await addMagnet(page, id!, pack.magnet);
  await expect(row(page, "TorBox").getByText(msg("debrid.state.plan"))).toBeVisible();
  await reconnect.click();
  await expect(row(page, "TorBox").getByRole("alert")).toBeVisible();
  await simulator.run("torbox", { subscribed: true });
  await reconnect.click();
  await expect(row(page, "TorBox").getByText(msg("debrid.state.ready"))).toBeVisible();
  await expect(reconnect).toHaveCount(0);
});

test("a login refuses everything until it has a choice, and its password can be copied", async ({ signedIn: page, context }) => {
  await store(page, { debrid: { accounts: [account(1, "torbox", "TorBox")] } });
  await page.goto(CLIENTS.path);
  await arrived(page, CLIENTS);
  const group = page.getByRole("group", { name: msg("torrent_clients.title") });
  // The same host as for SABnzbd, below a path of its own.
  await expect(group.getByLabel(msg("settings.sab.url_base"), { exact: true })).toHaveValue("/qbittorrent");

  await group.getByRole("button", { name: msg("torrent_clients.add") }).click();
  const sheet = page.getByRole("dialog", { name: msg("torrent_clients.sheet.title_add") });
  await sheet.getByLabel(msg("torrent_clients.sheet.name"), { exact: true }).fill("Sonarr");
  // With one account there is nothing to pick, but nobody chose what it may do.
  await expect(sheet.getByText(msg("torrent_clients.sheet.no_choice"))).toBeVisible();
  for (const choice of await sheet.getByRole("radio").all()) await expect(choice).not.toBeChecked();
  await sheet.getByRole("button", { name: msg("torrent_clients.sheet.submit_add") }).click();
  await expect(sheet).toBeHidden();
  await expect(row(page, "Sonarr").getByText(msg("torrent_clients.refuses.no_choice"))).toBeVisible();
  await expect(row(page, "Sonarr")).toContainText("TorBox");
  expect(await logins(page)).toMatchObject([{ name: "Sonarr", username: "sonarr", password: "********", downloads: null }]);

  await row(page, "Sonarr").getByRole("button", { name: msg("torrent_clients.edit", { name: "Sonarr" }) }).click();
  const edit = page.getByRole("dialog", { name: msg("torrent_clients.sheet.title_edit", { name: "Sonarr" }) });
  await edit.getByRole("radio", { name: msg("torrent_clients.policy.torbox.strict") }).click();
  await edit.getByRole("button", { name: msg("common.save_changes") }).click();
  await expect(edit).toBeHidden();
  await expect(row(page, "Sonarr").getByText(msg("torrent_clients.policy.torbox.strict"))).toBeVisible();
  const [login] = await logins(page);
  expect(login).toMatchObject({ downloads: false });

  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  await row(page, "Sonarr").getByRole("button", { name: msg("torrent_clients.copy_password", { name: "Sonarr" }) }).click();
  await expect(page.getByText(msg("common.copied"))).toBeVisible();
  const { value } = (await api(page).get(`/api/v1/settings/keys/torrents.clients.${login!.id}.password`)).json<{ value: string }>();
  expect(value).toHaveLength(32);
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(value);
});

test("a login that moves to another account asks again and saves the new choice", async ({ signedIn: page }) => {
  await store(page, { debrid: { accounts: [account(1, "torbox", "TorBox"), account(2, "real_debrid", "Real-Debrid")] } });
  await store(page, {
    torrents: { clients: [{ id: account(3, "torbox", "").id, name: "Radarr", username: "radarr", account: account(1, "torbox", "").id, downloads: false }] },
  });
  await page.goto(CLIENTS.path);
  await row(page, "Radarr").getByRole("button", { name: msg("torrent_clients.edit", { name: "Radarr" }) }).click();
  const sheet = page.getByRole("dialog");
  await expect(sheet.getByRole("radio", { name: msg("torrent_clients.policy.torbox.strict") })).toBeChecked();
  await sheet.getByRole("combobox", { name: msg("torrent_clients.sheet.account") }).click();
  await page.getByRole("option", { name: "Real-Debrid", exact: true }).click();
  await expect(sheet.getByText(msg("torrent_clients.sheet.choose_again"))).toBeVisible();
  const strict = sheet.getByRole("radio", { name: msg("torrent_clients.policy.real_debrid.strict") });
  await expect(strict).not.toBeChecked();
  // It refuses nearly everything there, and says so before anyone picks it.
  await expect(strict).toContainText(msg("torrent_clients.policy.real_debrid.strict_blurb"));
  await strict.click();
  await sheet.getByRole("radio", { name: msg("torrent_clients.policy.downloads") }).click();
  await sheet.getByRole("button", { name: msg("common.save_changes") }).click();
  await expect(sheet).toBeHidden();
  await expect(row(page, "Radarr").getByText(msg("torrent_clients.policy.downloads"))).toBeVisible();
  expect(await logins(page)).toMatchObject([{ name: "Radarr", account: account(2, "real_debrid", "").id, downloads: true }]);
});

test("the choice stays in the sheet when only the account could be saved", async ({ signedIn: page }) => {
  await store(page, { debrid: { accounts: [account(1, "torbox", "TorBox"), account(2, "real_debrid", "Real-Debrid")] } });
  await store(page, {
    torrents: { clients: [{ id: account(3, "torbox", "").id, name: "Radarr", username: "radarr", account: account(1, "torbox", "").id, downloads: true }] },
  });
  await page.goto(CLIENTS.path);
  await row(page, "Radarr").getByRole("button", { name: msg("torrent_clients.edit", { name: "Radarr" }) }).click();
  const sheet = page.getByRole("dialog");
  await sheet.getByRole("combobox", { name: msg("torrent_clients.sheet.account") }).click();
  await page.getByRole("option", { name: "Real-Debrid", exact: true }).click();
  await sheet.getByRole("radio", { name: msg("torrent_clients.policy.downloads") }).click();
  let saves = 0;
  await page.route("/api/v1/settings", (route) =>
    route.request().method() === "PATCH" && ++saves === 2 ? route.fulfill({ status: 500, json: { error: "placeholder-failure" } }) : route.fallback(),
  );
  await sheet.getByRole("button", { name: msg("common.save_changes") }).click();
  await expect(sheet.getByRole("alert")).toContainText("placeholder-failure");
  // In between the login refuses everything, which is the safe state.
  expect(await logins(page)).toMatchObject([{ account: account(2, "real_debrid", "").id, downloads: null }]);
  await expect(sheet.getByRole("radio", { name: msg("torrent_clients.policy.downloads") })).toBeChecked();
  await sheet.getByRole("button", { name: msg("common.save_changes") }).click();
  await expect(sheet).toBeHidden();
  expect(await logins(page)).toMatchObject([{ account: account(2, "real_debrid", "").id, downloads: true }]);
});

test("a login shows the app that calls with it, and its warnings", async ({ signedIn: page }) => {
  await store(page, { debrid: { accounts: [account(1, "torbox", "TorBox")] } });
  await store(page, {
    torrents: { clients: [{ id: account(3, "torbox", "").id, name: "Sonarr", username: "sonarr", account: account(1, "torbox", "").id, downloads: false }] },
  });
  await page.goto(CLIENTS.path);
  await expect(row(page, "Sonarr").getByText(msg("torrent_clients.unused"))).toBeVisible();
  // An app signs in the way it does at qBittorrent.
  const [login] = await logins(page);
  const { value } = (await api(page).get(`/api/v1/settings/keys/torrents.clients.${login!.id}.password`)).json<{ value: string }>();
  const version = await page.evaluate(async (password) => {
    await fetch("/qbittorrent/api/v2/auth/login", { method: "POST", body: new URLSearchParams({ username: "sonarr", password }) });
    return (await fetch("/qbittorrent/api/v2/app/webapiVersion")).status;
  }, value);
  expect(version).toBe(200);
  await page.reload();
  await expect(row(page, "Sonarr").getByText("Last call")).toBeVisible();
  const [status] = (await api(page).get("/api/v1/torrents/clients")).json<Schemas["TorrentClientStatus"][]>();
  for (const warning of status!.warnings) await expect(row(page, "Sonarr").getByText(warning)).toBeVisible();
  // Without an answer the page says why it cannot tell.
  await page.route("/api/v1/torrents/clients", (route) => route.fulfill({ status: 500, json: { error: "placeholder-failure" } }));
  await page.reload();
  await expect(page.getByText("placeholder-failure")).toBeVisible();
});

test("a long name of a login stays inside the sheet of its Arr", async ({ signedIn: page }) => {
  const login = account(3, "torbox", "").id;
  const long = "placeholder".repeat(9);
  await store(page, { debrid: { accounts: [account(1, "torbox", "TorBox")] } });
  await store(page, { torrents: { clients: [{ id: login, name: long, username: "arr", account: account(1, "torbox", "").id, downloads: false }] } });
  const arr = { id: account(4, "torbox", "").id, name: "Arr" };
  await store(page, { arr_instances: [{ ...arr, profile: "sonarr", url: "http://127.0.0.1:9", api_key: "placeholder-arr" }] });
  const status: Schemas["ArrInstanceStatus"] = {
    ...arr,
    checked_at_ms: Date.now(),
    clients: [],
    torrent_clients: [{ name: "infinidysk", categories: ["tv"], login }],
    warnings: [],
    queue_issues: [],
  };
  await page.route("/api/v1/arr/status", (route) => route.fulfill({ json: { categories: [], instances: [status] } satisfies Schemas["ArrStatus"] }));
  await page.goto("/settings/arr");
  await page.getByRole("button", { name: msg("arr.edit", { name: "Arr" }) }).click();
  const found = page.getByRole("dialog").getByRole("listitem").filter({ hasText: long });
  await expect(found).toContainText("infinidysk");
  expect(await found.evaluate((row) => row.scrollWidth - row.clientWidth)).toBeLessThanOrEqual(0);
});

test("an Arr that cannot show its torrent login looks fine", async ({ signedIn: page }) => {
  const arr = { id: account(4, "torbox", "").id, name: "Shows" };
  await store(page, { debrid: { accounts: [account(1, "torbox", "TorBox")] } });
  await store(page, {
    imports: { library_dirs: [{ path: "/placeholder-library", arr_path: "" }] },
    arr_instances: [{ ...arr, profile: "holyarrs", url: "http://127.0.0.1:9/sonarr", api_key: "placeholder-arr" }],
  });
  // The settings of the Arr come back masked and unchanged with those of a login.
  await store(page, { torrents: { clients: [{ id: account(3, "torbox", "").id, name: "Shows", username: "shows", account: account(1, "torbox", "").id, downloads: false }] } });
  const status: Schemas["ArrInstanceStatus"] = { ...arr, checked_at_ms: Date.now(), clients: [], torrent_clients: [], warnings: [], queue_issues: [] };
  await page.route("/api/v1/arr/status", (route) => route.fulfill({ json: { categories: [], instances: [status] } satisfies Schemas["ArrStatus"] }));
  await page.goto("/settings/arr");
  await expect(row(page, "Shows").getByText(msg("arr.connected"))).toBeVisible();
  await expect(row(page, "Shows").getByText(msg("arr.clients.none_here_torrents"))).toHaveCount(0);
  await page.getByRole("button", { name: msg("arr.edit", { name: "Shows" }) }).click();
  const sheet = page.getByRole("dialog");
  await expect(sheet.getByText(msg("arr.discovered.torrent_unseen"))).toBeVisible();
  await expect(sheet.getByText(msg("arr.discovered.torrent_none"))).toHaveCount(0);
});

test("the torrent logins come first where nothing uses Usenet", async ({ signedIn: page }) => {
  /** The parts of the page from the top. */
  const order = async () => {
    const parts = ["torrent_clients.title", "settings.sab.connection", "settings.sab.default_category"];
    const at = await Promise.all(parts.map(async (key) => ({ key, y: (await page.getByText(msg(key), { exact: true }).boundingBox())!.y })));
    return at.sort((a, b) => a.y - b.y).map(({ key }) => key);
  };
  await page.goto(CLIENTS.path);
  await arrived(page, CLIENTS);
  expect(await order()).toEqual(["settings.sab.connection", "settings.sab.default_category", "torrent_clients.title"]);
  // Until then one line says that there is a way, and asks for nothing.
  const group = page.getByRole("group", { name: msg("torrent_clients.title") });
  await expect(group.getByRole("link", { name: msg("settings.category.debrid.title") })).toHaveAttribute("href", "/settings/debrid");
  await expect(group.getByRole("button")).toHaveCount(0);
  await store(page, { debrid: { accounts: [account(1, "torbox", "TorBox")] } });
  await page.goto(CLIENTS.path);
  await arrived(page, CLIENTS);
  await expect(page.getByRole("heading", { name: msg("settings.sab.below_title") })).toBeVisible();
  // Torrents go to a category too.
  expect(await order()).toEqual(["torrent_clients.title", "settings.sab.default_category", "settings.sab.connection"]);
  await page.goto(MAIN.explorer.path);
  await arrived(page, MAIN.explorer);
  await expect(page.getByRole("combobox", { name: msg("explorer.filter.health") })).toHaveCount(0);
});

test("the Overview of a new install offers both sources, and one is enough", async ({ signedIn: page }) => {
  await page.goto(MAIN.overview.path);
  const usenet = page.getByRole("link", { name: msg("overview.start.usenet") });
  const debrid = page.getByRole("link", { name: msg("overview.start.debrid") });
  await expect(usenet).toBeVisible();
  await expect(debrid).toBeVisible();
  await debrid.click();
  await arrived(page, DEBRID);
  await store(page, { debrid: { accounts: [account(1, "real_debrid", "Real-Debrid")] } });
  await page.goto(MAIN.overview.path);
  await arrived(page, MAIN.overview);
  await expect(usenet).toHaveCount(0);
  await expect(debrid).toHaveCount(0);
  // Nothing asks a debrid-only install for a Usenet provider.
  await expect(page.getByRole("heading", { name: msg("overview.attention.title") })).toHaveCount(0);
});
