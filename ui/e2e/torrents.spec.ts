import type { Locator, Page } from "@playwright/test";
import { TOKENS } from "./debrid";
import { type Schemas, addMagnet, api, compact, expect, settled, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN } from "./routes";

// Torrent jobs of the real worker, against the simulated services.
test.use({ debrid: true });

const PATH = "/queue/torrents";
const ACCOUNT = "00000000-0000-4000-8000-000000000001";

/** Adds an account through the API. A torrent login is not needed to add a torrent by hand. */
async function connect(page: Page, service: Schemas["DebridService"] = "torbox") {
  const { revision } = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
  const accounts = [{ id: ACCOUNT, name: "Main account", service, token: TOKENS[service] }];
  expect((await api(page).patch("/api/v1/settings", { data: { revision, changes: { debrid: { accounts } } } })).status).toBe(200);
}

const jobs = async (page: Page, list: "active" | "finished") =>
  (await api(page).get(`/api/v1/torrents?list=${list}`)).json<Schemas["TorrentPage"]>().torrents;
const tab = (page: Page, name: string) => page.getByRole("navigation", { name: msg("queue.tabs.label") }).getByRole("link", { name });
const row = (page: Page, name: string) => page.getByRole("row").filter({ hasText: name });
const plot = (page: Page) => page.getByRole("group", { name: msg("overview.activity.chart_label") });
/** Both layouts hold the status; one shows at each width. */
const status = (page: Page, name: string, key: string) => row(page, name).getByText(msg(key), { exact: true }).filter({ visible: true });
const files = (name: string) => ({ name, files: [{ path: "one.mkv", size: 3_000_000 }, { path: "notes/two.mkv", size: 2_000_000 }] });
/** A job for a faked answer. */
const job = (n: number, state: Schemas["TorrentState"]): Schemas["TorrentJobView"] => ({
  id: `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`,
  name: `job-${n}`,
  category: "tv",
  state,
  paused: false,
  waiting: false,
  refused: false,
  attempts: 0,
  added_by: "person",
  downloads: false,
  total_bytes: 1_000_000,
  done_bytes: 0,
  speed_bps: 0,
  idle_ms: 0,
  seeds: 0,
  checked_files: 0,
  files_to_check: 0,
  created_at: Date.now() - n * 1000,
});

test("a Usenet-only install has no Torrents tab and asks nothing about torrents", async ({ signedIn: page }) => {
  const asked: string[] = [];
  page.on("request", (request) => {
    const { pathname } = new URL(request.url());
    if (/^\/api\/v1\/(torrents|debrid)/.test(pathname)) asked.push(pathname);
  });
  for (const route of [MAIN.overview, MAIN.stats, MAIN.explorer]) {
    await page.goto(route.path);
    await settled(page);
  }
  expect(asked).toEqual([]);
  // Health looks for files of a removed account, and keeps a failure of that to itself.
  const failing = /\/api\/v1\/health\/(hosted|kept)/;
  let failed = 0;
  await page.route(failing, (route) => {
    failed++;
    return route.fulfill({ status: 500, json: { error: "placeholder-failure" } });
  });
  await page.goto(MAIN.health.path);
  await settled(page);
  await expect.poll(() => failed).toBe(2);
  await expect(page.getByRole("heading", { name: msg("health.schedule.title") })).toBeVisible();
  await expect(page.getByText("placeholder-failure")).toHaveCount(0);
  await page.unroute(failing);
  await page.goto(MAIN.queue.path);
  await settled(page);
  await expect(page.getByRole("navigation", { name: msg("queue.tabs.label") })).toHaveCount(0);
  await connect(page);
  await page.goto(MAIN.queue.path);
  await expect(tab(page, msg("queue.tabs.usenet"))).toHaveAttribute("aria-current", "page");
  await tab(page, msg("queue.tabs.torrents")).click();
  await expect(page).toHaveURL(PATH);
  await expect(page.getByText(msg("torrents.empty.title"))).toBeVisible();
});

test("links and files are added together, and each says what became of it", async ({ signedIn: page, simulator }) => {
  const [link, file, uncached] = [await simulator.pack(files("by-link")), await simulator.pack(files("by-file")), await simulator.pack(files("not-cached"))];
  await simulator.run("torbox", { hold: { hash: uncached.hash, supply: { download: { rate: 1000 } } } });
  await connect(page);
  await page.goto(PATH);
  await page.getByRole("banner").or(page.getByRole("main")).getByRole("button", { name: msg("torrents.add.button") }).first().click();
  const dialog = page.getByRole("dialog", { name: msg("torrents.add.title") });
  await dialog.getByLabel(msg("torrents.add.links"), { exact: true }).fill(`${link.magnet}\n${uncached.magnet}\n`);
  await dialog.locator('input[type="file"]').setInputFiles([
    { name: "by-file.torrent", mimeType: "application/x-bittorrent", buffer: await simulator.torrent(file.hash) },
    { name: "broken.torrent", mimeType: "application/x-bittorrent", buffer: Buffer.from("no torrent") },
  ]);
  // Nothing is downloaded at the service unless someone allows it.
  await expect(dialog.getByRole("radio", { name: msg("torrent_clients.policy.torbox.strict") })).toBeChecked();
  await dialog.getByRole("button", { name: msg("torrents.add.button") }).click();

  const results = dialog.getByRole("listitem");
  await expect(results).toHaveCount(4);
  await expect(results.nth(0)).toContainText(msg("torrents.add.outcome.added"));
  await expect(results.nth(1)).toContainText(msg("torrents.add.outcome.refused"));
  await expect(results.nth(2)).toContainText(msg("torrents.add.outcome.added"));
  await expect(results.nth(3)).toContainText("broken.torrent");
  await expect(results.nth(3)).toContainText(msg("torrents.add.outcome.invalid"));
  await dialog.getByRole("button", { name: msg("common.close") }).first().click();

  await expect(status(page, "by-link", "torrents.state.completed")).toBeVisible();
  await expect(status(page, "by-file", "torrents.state.completed")).toBeVisible();
  await expect(status(page, "not-cached", "torrents.state.refused")).toBeVisible();
  const refused = (await jobs(page, "finished")).find((job) => job.name === "not-cached")!;
  // The server writes the reason.
  await expect(row(page, "not-cached").getByText(refused.reason!)).toBeVisible();

  // Refused ones can be left out, or shown alone.
  await page.getByRole("combobox", { name: msg("queue.filter.label") }).click();
  await page.getByRole("option", { name: msg("torrents.state.refused") }).click();
  await expect(row(page, "by-link")).toHaveCount(0);
  await expect(row(page, "not-cached")).toBeVisible();
  await page.getByRole("combobox", { name: msg("queue.filter.label") }).click();
  await page.getByRole("option", { name: msg("torrents.state.failed") }).click();
  await expect(page.getByText(msg("torrents.no_results"))).toBeVisible();
  await page.getByRole("button", { name: msg("common.clear_filters") }).click();

  // From the job to the file it published.
  await row(page, "by-link").getByRole("button", { name: msg("common.more_actions", { name: "by-link" }) }).or(row(page, "by-link").getByRole("button", { name: msg("torrents.action.details") })).first().click();
  const sheet = page.getByRole("dialog", { name: "by-link" });
  await expect(sheet.getByRole("link", { name: "notes/two.mkv" })).toBeVisible();
  await sheet.getByRole("link", { name: "notes/two.mkv" }).click();
  const file_sheet = page.getByRole("dialog", { name: "two.mkv" });
  await expect(file_sheet).toContainText("/content/uncategorized/by-link/notes/two.mkv");
  await expect(file_sheet).toContainText(msg("explorer.hosted.source", { service: "TorBox" }));
  await expect(file_sheet.getByRole("link", { name: "Main account" })).toHaveAttribute("href", "/settings/debrid");
  // Nothing about articles, PAR2, NZBs or the article cache fits this file.
  for (const usenet of ["explorer.details.recheck", "explorer.details.repair", "explorer.details.export_nzb"]) {
    await expect(file_sheet.getByRole("button", { name: msg(usenet), exact: true })).toHaveCount(0);
  }
  for (const usenet of ["explorer.details.nzb", "explorer.details.encrypted", "explorer.details.health_history"]) {
    await expect(file_sheet.getByText(msg(usenet), { exact: true }).filter({ visible: true })).toHaveCount(0);
  }
  await expect(file_sheet.getByRole("alert")).toHaveCount(0);
  await file_sheet.getByRole("button", { name: msg("explorer.action.remove") }).click();
  const removal = page.getByRole("dialog", { name: msg("explorer.remove.title") });
  await expect(removal).toContainText(msg("explorer.remove.stays_at_service", { service: "TorBox" }));
  await removal.getByRole("button", { name: msg("common.cancel") }).click();

  // Check access reads a little of it and says so. The server writes the answer.
  const check = file_sheet.getByRole("button", { name: msg("hosted.check.button") });
  await check.click();
  await expect(file_sheet.getByRole("status")).toContainText("This file can be read");
  await expect(file_sheet.getByText(msg("hosted.state.available"), { exact: true })).toBeVisible();

  // The plan ends: the file says why it cannot be played, and offers nothing that cannot work.
  const actions = ["explorer.action.play", "explorer.action.download"].map((key) => file_sheet.getByRole("button", { name: msg(key), exact: true }));
  for (const action of actions) await expect(action).toBeEnabled();
  await simulator.run("torbox", { subscribed: false });
  // Any request to the service tells it.
  await check.click();
  const reason = file_sheet.getByText(msg("explorer.hosted.down_plan", { service: "TorBox" }));
  await expect(reason).toBeVisible();
  for (const action of actions) await expect(action).toBeDisabled();
  await expect(check).toHaveCount(0);
  await expect(file_sheet.getByRole("link", { name: msg("torrent_clients.account_link") })).toHaveAttribute("href", "/settings/debrid");
  await simulator.run("torbox", { subscribed: true });
  await file_sheet.getByRole("button", { name: msg("debrid.reconnect") }).click();
  await expect(reason).toHaveCount(0);
  for (const action of actions) await expect(action).toBeEnabled();
});

test("what was added leaves the form, and Real-Debrid waits for a choice", async ({ signedIn: page, simulator }) => {
  const first = await simulator.pack(files("first"));
  await connect(page, "real_debrid");
  await page.goto(PATH);
  // Held, a torrent is stored and answered at once. The first one after a start would wait for its turn there.
  await page.getByRole("button", { name: msg("torrents.pause_all") }).click();
  await expect(page.getByText(msg("torrents.paused.title"), { exact: true })).toBeVisible();
  await page.getByRole("button", { name: msg("torrents.add.button") }).first().click();
  const dialog = page.getByRole("dialog", { name: msg("torrents.add.title") });
  const submit = dialog.getByRole("button", { name: msg("torrents.add.button") });
  await dialog.getByLabel(msg("torrents.add.links"), { exact: true }).fill(`${first.magnet}\nmagnet:?xt=urn:btih:broken\n ${first.magnet}`);
  for (const choice of await dialog.getByRole("radio").all()) await expect(choice).not.toBeChecked();
  await expect(dialog.getByText(msg("torrents.add.choose"))).toBeVisible();
  await expect(submit).toBeDisabled();
  await dialog.getByRole("radio", { name: msg("torrent_clients.policy.downloads") }).click();
  // On a phone the choices are longer than the screen, and the button stays in view.
  await expect(submit).toBeInViewport({ ratio: 1 });
  const edge = (await dialog.boundingBox())!;
  const footer = (await dialog.locator('[data-slot="dialog-footer"]').boundingBox())!;
  expect(Math.abs(edge.y + edge.height - footer.y - footer.height)).toBeLessThan(2);
  await submit.click();
  // The line that was pasted twice counts once.
  await expect(dialog.getByRole("listitem")).toHaveCount(2);
  await dialog.getByRole("button", { name: msg("torrents.add.back") }).click();
  const links = dialog.getByLabel(msg("torrents.add.links"), { exact: true });
  await expect(links).toHaveValue("magnet:?xt=urn:btih:broken");
  // Nothing typed goes without a question, whichever way the dialog is closed.
  const question = page.getByRole("alertdialog", { name: msg("common.discard.title") });
  await page.keyboard.press("Escape");
  await question.getByRole("button", { name: msg("common.discard.keep") }).click();
  await expect(question).toHaveCount(0);
  await expect(links).toHaveValue("magnet:?xt=urn:btih:broken");
  await dialog.getByRole("button", { name: msg("common.cancel") }).click();
  await question.getByRole("button", { name: msg("common.discard.confirm") }).click();
  await expect(dialog).toHaveCount(0);
  // The choice belonged to that visit of the dialog, and so did the link.
  await page.getByRole("button", { name: msg("torrents.add.button") }).first().click();
  for (const choice of await dialog.getByRole("radio").all()) await expect(choice).not.toBeChecked();
  await expect(links).toHaveValue("");
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(question).toHaveCount(0);
});

test("the tab stays with its jobs when the account is gone, and one switched off is named", async ({ signedIn: page, simulator }) => {
  const pack = await simulator.pack(files("kept"));
  await connect(page);
  expect(await addMagnet(page, ACCOUNT, pack.magnet)).toBe("added");
  await expect.poll(async () => (await jobs(page, "finished"))[0]?.state).toBe("completed");
  const store = async (accounts: object[]) => {
    const { revision } = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
    expect((await api(page).patch("/api/v1/settings", { data: { revision, changes: { debrid: { accounts } } } })).status).toBe(200);
  };
  await store([{ id: ACCOUNT, name: "Main account", service: "torbox", token: "********", enabled: false }]);
  await page.goto(PATH);
  const link = page.getByRole("main").getByRole("link", { name: msg("settings.category.debrid.title"), exact: true });
  await expect(page.getByText("Every debrid account is disabled")).toBeVisible();
  await expect(link).toHaveAttribute("href", "/settings/debrid");
  await expect(page.getByRole("button", { name: msg("torrents.add.button") }).first()).toBeDisabled();
  await store([]);
  await page.goto(MAIN.queue.path);
  await tab(page, msg("queue.tabs.torrents")).click();
  await expect(row(page, "kept")).toBeVisible();
  // A link can ask for the refused ones.
  await page.goto(`${PATH}?status=refused`);
  await expect(page.getByRole("combobox", { name: msg("queue.filter.label") })).toHaveText(msg("torrents.state.refused"));
  await expect(page.getByText(msg("torrents.no_results"))).toBeVisible();
});

test("a failed poll keeps the list, and a failed search keeps the box", async ({ signedIn: page, simulator }) => {
  // Each read is tried several times before it counts as failed.
  test.slow();
  const pack = await simulator.pack({ name: "slow", files: [{ path: "one.mkv", size: 50_000_000 }] });
  await simulator.run("torbox", { hold: { hash: pack.hash, supply: { download: { rate: 100_000 } } } });
  await connect(page);
  expect(await addMagnet(page, ACCOUNT, pack.magnet, true)).toBe("added");
  await page.goto(PATH);
  await expect(row(page, "slow")).toBeVisible();
  let failed = 0;
  await page.route((url) => url.pathname === "/api/v1/torrents", (route) => {
    failed++;
    return route.fulfill({ status: 500, json: { error: "placeholder-failure" } });
  });
  await expect.poll(() => failed, { timeout: 10_000 }).toBeGreaterThan(0);
  await expect(page.getByText("placeholder-failure")).toBeVisible();
  await expect(row(page, "slow")).toBeVisible();
  // The details keep what they showed too.
  const { id } = (await jobs(page, "active"))[0]!;
  await row(page, "slow").getByRole("button", { name: msg("common.more_actions", { name: "slow" }) }).click();
  await page.getByRole("menuitem", { name: msg("torrents.action.details") }).click();
  const sheet = page.getByRole("dialog", { name: "slow" });
  await expect(sheet.getByText(id)).toBeVisible();
  await page.route(`/api/v1/torrents/${id}`, (route) => route.fulfill({ status: 500, json: { error: "placeholder-details" } }));
  await expect(sheet.getByText("placeholder-details")).toBeVisible({ timeout: 10_000 });
  await expect(sheet.getByText(id)).toBeVisible();
  await page.keyboard.press("Escape");
  // The error of an action goes when the next one starts.
  await page.route(`/api/v1/torrents/${id}/pause`, (route) => route.fulfill({ status: 500, json: { error: "placeholder-action" } }));
  await row(page, "slow").getByRole("button", { name: msg("queue.action.pause") }).click();
  await expect(page.getByText("placeholder-action")).toBeVisible();
  await page.getByRole("button", { name: msg("torrents.pause_all") }).click();
  await expect(page.getByText(msg("torrents.paused.title"), { exact: true })).toBeVisible();
  await expect(page.getByText("placeholder-action")).toHaveCount(0);
  const search = page.getByRole("textbox", { name: msg("queue.search") });
  await search.fill("slo");
  await expect(page.getByRole("alert")).toContainText("placeholder-failure");
  await expect(search).toBeFocused();
  await expect(search).toHaveValue("slo");
  await page.unrouteAll();
  await search.fill("slow");
  await expect(row(page, "slow")).toBeVisible();
});

test("the reason of a torrent that waits or failed opens its details", async ({ signedIn: page, simulator }) => {
  const pack = await simulator.pack(files("waits"));
  await connect(page);
  await page.goto(PATH);
  await page.getByRole("button", { name: msg("torrents.pause_all") }).click();
  await expect(page.getByText(msg("torrents.paused.title"), { exact: true })).toBeVisible();
  // Overview tells it too.
  await page.goto(MAIN.overview.path);
  await expect(page.getByRole("link", { name: msg("overview.attention.torrents_paused") })).toHaveAttribute("href", "/queue/torrents");
  await page.goto(PATH);
  expect(await addMagnet(page, ACCOUNT, pack.magnet)).toBe("added");
  await expect(status(page, "waits", "queue.status.waiting")).toBeVisible();
  const reason = row(page, "waits").getByRole("button", { name: "All torrents are paused." });
  // On a phone, the status above the reason opens the details as well.
  if (compact(page)) {
    const box = (await status(page, "waits", "queue.status.waiting").boundingBox())!;
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
  } else await reason.click();
  await expect(page.getByRole("dialog", { name: "waits" })).toContainText("All torrents are paused.");
});

test("Health lists a torrent file that cannot be read once, with Check access as its next step", async ({ signedIn: page, simulator }) => {
  const pack = await simulator.pack(files("broken"));
  await connect(page);
  expect(await addMagnet(page, ACCOUNT, pack.magnet)).toBe("added");
  await expect.poll(async () => (await jobs(page, "finished"))[0]?.state).toBe("completed");
  await page.goto(MAIN.health.path);
  await settled(page);
  const section = page.getByRole("region", { name: msg("hosted.title") });
  await expect(section).toContainText("Main account");
  await expect(section.getByRole("table")).toHaveCount(0);
  // Nothing on this page is about articles without a Usenet provider.
  await expect(page.getByRole("heading", { name: msg("health.schedule.title") })).toHaveCount(0);

  const [file] = (await api(page).get("/api/v1/files?kind=torrent_file")).json<Schemas["FilePage"]>().entries;
  await simulator.run("torbox", { file_fault: { when: "always", fault: { wrong_total: 7 } } });
  const report = (await api(page).post(`/api/v1/files/${file!.item_id}/check-access`)).json<Schemas["AccessReport"]>();
  expect(report.result, report.message).toBe("read_failed");
  await page.goto(MAIN.health.path);
  const item = section.getByRole("row").filter({ hasText: file!.name });
  await expect(item.getByText(msg("hosted.state.read_failed"), { exact: true }).filter({ visible: true })).toBeVisible();
  await expect(item).toContainText(report.health.summary);
  // The same answer again is said once, with the time of the check.
  await item.getByRole("button", { name: msg("hosted.check.button") }).click();
  await expect(item.getByRole("status")).toHaveText(/^Checked at .+, nothing changed\.$/);
  await expect(item.getByText(report.health.summary)).toHaveCount(1);
  await page.goto(MAIN.overview.path);
  await expect(page.getByRole("link", { name: msg("overview.attention.torrent_files", { count: 1 }) })).toHaveAttribute("href", "/health");

  await simulator.run("torbox", "clear_faults");
  await page.goto(MAIN.health.path);
  await item.getByRole("button", { name: msg("hosted.check.button") }).click();
  await expect(page.getByText("This file can be read").first()).toBeVisible();
  await expect(item).toHaveCount(0);

  // An account that stops is told once, not for each of its files.
  await simulator.run("torbox", "revoke_token");
  expect((await api(page).post(`/api/v1/debrid/accounts/${ACCOUNT}/reconnect`)).status).toBe(409);
  await expect(section.getByRole("link", { name: msg("torrent_clients.account_link") })).toBeVisible();
  await expect(section.getByRole("listitem")).toHaveCount(1);
  await expect(section.getByRole("table")).toHaveCount(0);
});

test("a running torrent shows its progress, and only its own pause holds it", async ({ signedIn: page, simulator }) => {
  const pack = await simulator.pack({ name: "slow", files: [{ path: "one.mkv", size: 50_000_000 }] });
  await simulator.run("torbox", { hold: { hash: pack.hash, supply: { download: { rate: 500_000 } } } });
  await connect(page);
  await page.goto(PATH);
  await page.getByRole("button", { name: msg("torrents.pause_all") }).click();
  await expect(page.getByText(msg("torrents.paused.title"), { exact: true })).toBeVisible();
  // The NZB queue goes on.
  expect((await api(page).get("/api/v1/queue/paused")).json()).toEqual({ paused: false });
  await page.getByRole("button", { name: msg("torrents.resume_all") }).click();
  await expect(page.getByText(msg("torrents.paused.title"))).toHaveCount(0);

  await page.getByRole("button", { name: msg("torrents.add.button") }).first().click();
  const dialog = page.getByRole("dialog", { name: msg("torrents.add.title") });
  await dialog.locator('input[type="file"]').setInputFiles({ name: "slow.torrent", mimeType: "application/x-bittorrent", buffer: await simulator.torrent(pack.hash) });
  await dialog.getByRole("radio", { name: msg("torrent_clients.policy.downloads") }).click();
  await dialog.getByRole("button", { name: msg("torrents.add.button") }).click();
  await expect(dialog).toBeHidden();
  const progress = row(page, "slow").getByRole("progressbar", { name: msg("torrents.progress", { name: "slow" }) }).filter({ visible: true });
  await expect(progress).toBeVisible({ timeout: 15_000 });

  await row(page, "slow").getByRole("button", { name: msg("queue.action.pause") }).click();
  await expect(status(page, "slow", "queue.status.paused")).toBeVisible();
  expect((await jobs(page, "active"))[0]).toMatchObject({ name: "slow", paused: true, downloads: true });
  await row(page, "slow").getByRole("button", { name: msg("queue.action.resume") }).click();
  await expect(progress).toBeVisible();

  await row(page, "slow").getByRole("button", { name: msg("common.more_actions", { name: "slow" }) }).click();
  await page.getByRole("menuitem", { name: msg("queue.action.remove") }).click();
  const confirm = page.getByRole("alertdialog", { name: msg("torrents.remove.title") });
  // It was added by hand, so there is no Arr to speak of.
  await expect(confirm).toContainText(msg("torrents.remove.running_by_hand", { service: "TorBox" }));
  await confirm.getByRole("button", { name: msg("queue.action.remove") }).click();
  await expect(page.getByText(msg("torrents.empty.title"))).toBeVisible();
  expect(await jobs(page, "active")).toEqual([]);
});

/** Opens the tab with one running torrent, which is as `state` says at each read. `null` is a read that fails. */
async function openJob(page: Page, state: () => Partial<Schemas["TorrentJobView"]> | null) {
  await connect(page);
  const answer = () => ({ ...job(1, "downloading"), service: "torbox" as const, total_bytes: 4_000_000_000, done_bytes: 1_640_000_000, ...state() });
  await page.route((url) => url.pathname === "/api/v1/torrents", (route) => {
    if (!state()) return route.fulfill({ status: 500, json: { error: "placeholder-failure" } });
    const active = new URL(route.request().url()).searchParams.get("list") === "active";
    return route.fulfill({ json: { torrents: active ? [answer()] : [], total: active ? 1 : 0 } });
  });
  await page.route(`/api/v1/torrents/${job(1, "downloading").id}`, (route) =>
    route.fulfill({ json: { ...answer(), in_account: true, notes: [], files: [], file_count: 0 } satisfies Schemas["TorrentDetails"] }),
  );
  await page.goto(PATH);
  return row(page, "job-1");
}

test("a running torrent shows its step, how far it is, the time left and the speed, also in its details", async ({ signedIn: page }) => {
  const item = await openJob(page, () => ({ speed_bps: 20_000_000 }));
  await expect(status(page, "job-1", "torrents.state.downloading")).toBeVisible();
  const complete = async (place: Locator) => {
    await expect(place.getByText(msg("torrents.downloading_at", { service: "TorBox" }), { exact: true })).toBeVisible();
    await expect(place.getByText("41%")).toBeVisible();
    await expect(place.getByText(msg("progress.time_left", { time: "1 min 58 s" }))).toBeVisible();
    await expect(place.getByText(msg("torrents.amount", { done: "1.6 GB", total: "4.0 GB" }))).toBeVisible();
    await expect(place.getByText("20.0 MB/s")).toBeVisible();
    await expect(place.getByRole("progressbar", { name: msg("torrents.progress", { name: "job-1" }) })).toHaveAttribute("aria-valuenow", "41");
  };
  await complete(item);
  await item.getByRole("button", { name: msg("common.more_actions", { name: "job-1" }) }).click();
  await page.getByRole("menuitem", { name: msg("torrents.action.details") }).click();
  await complete(page.getByRole("dialog", { name: "job-1" }));
});

test("a torrent that stands still says for how long, and one that waits does not look stuck", async ({ signedIn: page }) => {
  let state: Partial<Schemas["TorrentJobView"]> = { idle_ms: 240_000 };
  const item = await openJob(page, () => state);
  const left = item.getByText(/ left$/);
  await expect(item.getByText(msg("progress.idle", { time: "4 min" }))).toBeVisible();
  await expect(left).toHaveCount(0);

  // A short pause of the download is no problem, but without a speed there is no time.
  state = { idle_ms: 20_000 };
  await page.reload();
  await expect(item.getByText("41%")).toBeVisible();
  await expect(left).toHaveCount(0);
  await expect(item.getByText(/No progress/)).toHaveCount(0);

  const reason = "The account is disabled.";
  for (const [waits, key] of [
    [{ waiting: true, reason }, "queue.status.waiting"],
    [{ state: "submitted" }, "torrents.state.submitted"],
    [{ state: "resolving" }, "torrents.state.resolving"],
  ] as const) {
    state = waits;
    await page.reload();
    await expect(status(page, "job-1", key)).toBeVisible();
    await expect(item.getByRole("progressbar")).toHaveCount(0);
    await expect(item.getByText(reason)).toHaveCount("reason" in waits ? 1 : 0);
  }
});

test("the check of a torrent counts its files, and nothing moves once a read fails", async ({ signedIn: page }) => {
  let state: Partial<Schemas["TorrentJobView"]> | null = { state: "verifying", checked_files: 3, files_to_check: 12 };
  const item = await openJob(page, () => state);
  const bar = item.getByRole("progressbar");
  await expect(item.getByText(msg("torrents.checking", { done: 3, count: 12 }))).toBeVisible();
  await expect(bar).toHaveAttribute("aria-valuenow", "25");

  state = { speed_bps: 20_000_000 };
  await page.reload();
  await expect(item.getByText(/ left$/)).toBeVisible();
  state = null;
  await expect(page.getByText("placeholder-failure")).toBeVisible({ timeout: 10_000 });
  await expect(item.getByText("41%")).toBeVisible();
  await expect(item.getByText(/ left$/)).toHaveCount(0);
  await expect(item.getByText(/B\/s/)).toHaveCount(0);

  // The amount is not known, so the bar moves, but only while the reads work.
  const moving = bar.locator('[data-slot="progress-segment"]');
  state = { state: "publishing" };
  await page.reload();
  await expect(bar).not.toHaveAttribute("aria-valuenow");
  await expect(moving).toHaveCount(1);
  state = null;
  await expect(page.getByText("placeholder-failure")).toBeVisible({ timeout: 10_000 });
  await expect(moving).toHaveCount(0);
});

test("the Torrents tab leaves the seen marker of the Usenet tab alone", async ({ signedIn: page }) => {
  await connect(page);
  await page.goto(MAIN.queue.path);
  await settled(page);
  const marker = () => page.evaluate(() => localStorage.getItem("infinidysk.queue.seen-through"));
  await page.evaluate(() => localStorage.setItem("infinidysk.queue.seen-through", "1000"));
  const history: string[] = [];
  page.on("request", (request) => {
    if (new URL(request.url()).pathname === "/api/v1/history") history.push(request.url());
  });
  await page.goto(PATH);
  await expect(page.getByText(msg("torrents.empty.title"))).toBeVisible();
  expect(await marker()).toBe("1000");
  expect(history, "the Torrents tab reads no NZB history").toEqual([]);
});

test("a file kept for its replacement says so, and a person can end that", async ({ signedIn: page, simulator }) => {
  const pack = await simulator.pack(files("kept"));
  await connect(page);
  expect(await addMagnet(page, ACCOUNT, pack.magnet)).toBe("added");
  await expect.poll(async () => (await jobs(page, "finished"))[0]?.state).toBe("completed");
  const [file] = (await api(page).get("/api/v1/files?kind=torrent_file")).json<Schemas["FilePage"]>().entries;
  // Only an Arr that replaces a file makes one, so the answers are made here. `debrid.rs` tests the real ones.
  let kept: Schemas["KeptFile"][] = [
    { id: ACCOUNT, item_id: file!.item_id!, name: file!.name, path: file!.path, arr: ACCOUNT, arr_name: "Sonarr", reason: "upgrade", since: Date.now() - 2 * 86_400_000 },
  ];
  await page.route((url) => url.pathname.startsWith("/api/v1/health/kept"), (route) => {
    if (route.request().method() !== "DELETE") return route.fulfill({ json: { files: kept, total: kept.length, overdue: kept.length } });
    expect(new URL(route.request().url()).pathname).toBe(`/api/v1/health/kept/${ACCOUNT}`);
    kept = [];
    return route.fulfill({ status: 204 });
  });
  // It outlives the account and the login.
  const { revision } = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
  expect((await api(page).patch("/api/v1/settings", { data: { revision, changes: { debrid: { accounts: [] } } } })).status).toBe(200);
  await page.goto(MAIN.health.path);
  await expect(page.getByRole("heading", { name: msg("kept.overdue", { count: 1 }) })).toBeVisible();
  await page.getByRole("link", { name: file!.name }).click();
  const sheet = page.getByRole("dialog", { name: file!.name });
  await expect(sheet.getByText(msg("kept.title"))).toBeVisible();
  await expect(sheet).toContainText("Sonarr");
  await sheet.getByRole("button", { name: msg("kept.end") }).click();
  const confirm = page.getByRole("alertdialog", { name: msg("kept.end_title") });
  await expect(confirm).toContainText(msg("kept.end_torrent"));
  // The same for a Usenet file, which goes at once when no Arr has it.
  await confirm.getByRole("button", { name: msg("common.cancel") }).click();
  const details = `/api/v1/files/${file!.item_id}`;
  await page.route(details, async (route) => {
    const real = (await api(page).get(details)).json<Schemas["FileDetails"]>();
    await route.fulfill({ json: { ...real, entry: { ...real.entry, source: "usenet", hosted: null } } });
  });
  await page.reload();
  await sheet.getByRole("button", { name: msg("kept.end") }).click();
  await expect(confirm).toContainText(msg("kept.end_usenet"));
  await confirm.getByRole("button", { name: msg("kept.end") }).click();
  await expect(sheet.getByText(msg("kept.title"))).toHaveCount(0);
  expect(kept).toEqual([]);
});

test("an install without Usenet counts what comes from debrid, apart from providers", async ({ signedIn: page, simulator }) => {
  const pack = await simulator.pack({ name: "played", files: [{ path: "played.mkv", size: 4_000_000 }] });
  await connect(page);
  await page.goto(MAIN.overview.path);
  // Any page of the server can add it: the browser holds the session.
  expect(await addMagnet(page, ACCOUNT, pack.magnet)).toBe("added");
  await expect.poll(async () => (await jobs(page, "finished"))[0]?.state).toBe("completed");
  const [file] = (await api(page).get("/api/v1/files?kind=torrent_file")).json<Schemas["FilePage"]>().entries;
  const { url } = (await api(page).post("/api/v1/links", { data: { path: file!.path } })).json<Schemas["LinkView"]>();
  expect(await page.evaluate(async (link) => (await (await fetch(link)).arrayBuffer()).byteLength, url)).toBe(4_000_000);

  // At least the whole file came from the service. The history takes a sample every 2 s.
  const history = async () => (await api(page).get("/api/v1/overview?window=1h")).json<Schemas["Overview"]>();
  await expect.poll(async () => (await history()).debrid[0]?.served_bytes ?? 0, { timeout: 10_000 }).toBeGreaterThanOrEqual(4_000_000);
  await page.goto(MAIN.overview.path);
  await settled(page);
  const main = page.getByRole("main");
  await expect(main.getByText(msg("overview.now.from_debrid"))).toBeVisible();
  for (const usenet of ["overview.now.article_memory", "overview.totals.misses", "overview.totals.cache"]) {
    await expect(main.getByText(msg(usenet), { exact: true })).toHaveCount(0);
  }
  // The same chart as with Usenet. Its bars are solid: there is no other source to tell them from.
  await expect(main.getByRole("button", { name: /^Playback · [4-9]\.\d MB$/ })).toBeVisible();
  await expect(main.getByRole("button", { name: /^Debrid · / })).toHaveCount(0);
  await expect(plot(page).locator('[fill^="var(--color-chart-playback)"]')).not.toHaveCount(0);
  await expect(plot(page).locator('[fill^="url("]')).toHaveCount(0);
  await expect(main.getByText(msg("overview.totals.imports"), { exact: true }).locator("xpath=following-sibling::dd[1]")).toHaveText("1");
  await expect(page.getByRole("heading", { name: msg("overview.start.title") })).toHaveCount(0);

  // What an Arr needs from a person is told on the tab this install uses.
  const issue: Schemas["ArrQueueIssue"] = { kind: "download", title: "<release-name>", messages: ["Import requires a decision"] };
  const arr = { id: ACCOUNT, name: "Arr", clients: [], torrent_clients: [], warnings: [], queue_issues: [issue] };
  await page.route("/api/v1/arr/status", (route) => route.fulfill({ json: { categories: [], instances: [arr] } satisfies Schemas["ArrStatus"] }));
  await page.goto(MAIN.overview.path);
  await page.getByRole("link", { name: msg("overview.attention.arr_needs_you", { count: 1 }), exact: true }).click();
  await expect(page).toHaveURL(`${PATH}#arr-issues`);
  await expect(page.getByRole("button", { name: msg("queue.issues.downloads") })).toHaveAttribute("aria-expanded", "true");

  const { debrid, totals } = await history();
  expect(debrid[0]!.fetched_bytes).toBeGreaterThanOrEqual(4_000_000);
  expect(totals.fetched).toBe(0);
  await page.goto(MAIN.stats.path);
  await settled(page);
  const accounts = main.getByRole("table").filter({ hasText: msg("stats.debrid.received") });
  const account = accounts.getByRole("row", { name: /Main account/ });
  await expect(account).toContainText("TorBox");
  await expect(account).toContainText(/[1-9][\d.]* MB/);
  await expect(main.getByText(msg("stats.debrid.description.day"))).toBeVisible();
  await main.getByRole("radio", { name: "1 h" }).click();
  await expect(main.getByText(msg("stats.debrid.description.hour"))).toBeVisible();

  // Gone from the settings, it keeps its numbers and has no name.
  const { revision } = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
  expect((await api(page).patch("/api/v1/settings", { data: { revision, changes: { debrid: { accounts: [] } } } })).status).toBe(200);
  await page.goto(MAIN.stats.path);
  await expect(accounts.getByRole("row", { name: msg("stats.debrid.removed") })).toContainText(/[1-9][\d.]* MB/);
});

test("the activity tells Usenet and debrid apart by the fill, and the legend hides either", async ({ signedIn: page }) => {
  const real = (await api(page).get("/api/v1/overview")).json<Schemas["Overview"]>();
  const last = real.points.at(-1)!;
  // A bucket with both, and one that only debrid filled. 9 GB in 15 minutes are 10 MB/s.
  const points: Schemas["Point"][] = [
    { ...last, ts: last.ts - 1_800_000, fetched: 9e9, stream_bytes: 9e9, debrid: { ...last.debrid, stream_bytes: 4.5e9 } },
    { ...last, ts: last.ts - 900_000, peak_download_bps: 42e6, debrid: { ...last.debrid, queue_bytes: 9e9, imports: 2, errors: 1, checks: 5, unhealthy: 1 } },
    last,
  ];
  const overview: Schemas["Overview"] = { ...real, points, totals: { ...real.totals, fetched: 9e9, imports: 3, import_ms: 3000, healthy: 7 } };
  // The last hour has Usenet alone.
  const hour: Schemas["Overview"] = { ...overview, window: "1h", points: [{ ...points[0]!, debrid: last.debrid }, last] };
  await page.route("/api/v1/overview?*", (route) => route.fulfill({ json: route.request().url().includes("window=1h") ? hour : overview }));
  await page.goto(MAIN.overview.path);
  await settled(page);
  const main = page.getByRole("main");
  const bars = { solid: plot(page).locator('svg > g > [fill^="var(--color-chart"]'), lined: plot(page).locator('svg > g > [fill^="url("]') };
  await expect(bars.solid).toHaveCount(1);
  await expect(bars.lined).toHaveCount(2);
  const [usenet, debrid] = [main.getByRole("button", { name: "Usenet · 9.0 GB" }), main.getByRole("button", { name: "Debrid · 14 GB" })];
  await expect(main.getByRole("button", { name: "Playback · 14 GB" })).toBeVisible();
  // The numbers above the plot count both, whatever the legend hides.
  const downloaded = main.getByText(msg("overview.activity.downloaded"), { exact: true }).locator("xpath=..");
  await expect(downloaded).toContainText("23 GB");
  await expect(downloaded).toContainText("peak 42 MB/s");
  await plot(page).focus();
  await page.keyboard.press("ArrowLeft");
  await page.keyboard.press("ArrowLeft");
  await expect(plot(page)).toContainText("10.0 MB/s from Usenet");
  await expect(plot(page)).toContainText("5.0 MB/s from debrid");

  await usenet.click();
  await expect(usenet).toHaveAttribute("aria-pressed", "false");
  await expect(bars.solid).toHaveCount(0);
  await expect(bars.lined).toHaveCount(2);
  // A window without debrid has no switches, so it hides nothing.
  await main.getByRole("radio", { name: "1 h" }).click();
  await expect(bars.solid).toHaveCount(1);
  await expect(usenet).toHaveCount(0);
  await main.getByRole("radio", { name: "24 h" }).click();
  await expect(bars.solid).toHaveCount(0);
  await usenet.click();
  // Its errors go with it. They stand in a lane below the bars.
  const errors = plot(page).locator('svg > g > [fill="var(--color-destructive)"]');
  await expect(errors).toHaveCount(1);
  await debrid.click();
  await expect(bars.solid).toHaveCount(1);
  await expect(bars.lined).toHaveCount(0);
  await expect(errors).toHaveCount(0);
  await expect(downloaded).toContainText("23 GB");

  // The tiles count both as well.
  const tile = (label: string) => main.getByText(msg(label), { exact: true }).locator("xpath=..");
  await expect(tile("overview.totals.imports")).toContainText("5");
  await expect(tile("overview.totals.imports")).toContainText("2 torrents");
  await expect(tile("overview.totals.checks")).toContainText("12");
  await expect(tile("overview.totals.checks")).toContainText("1 unhealthy");
});

test("running and finished torrents page as one list, which stays in view when it gets shorter", async ({ signedIn: page }) => {
  await connect(page);
  const running = Array.from({ length: 3 }, (_, n) => job(n + 1, "resolving"));
  let finished = Array.from({ length: 48 }, (_, n) => job(n + 4, "completed"));
  await page.route((url) => url.pathname === "/api/v1/torrents", (route) => {
    const query = new URL(route.request().url()).searchParams;
    const all = query.get("list") === "finished" ? finished : running;
    const offset = Number(query.get("offset") ?? 0);
    return route.fulfill({ json: { torrents: all.slice(offset, offset + Number(query.get("limit"))), total: all.length } });
  });
  await page.goto(PATH);
  // The header row, then 3 running and 47 finished ones.
  await expect(page.getByRole("row")).toHaveCount(51);
  await page.getByRole("button", { name: msg("common.pager.next") }).click();
  await expect(page.getByRole("row")).toHaveCount(2);
  await expect(row(page, "job-51")).toBeVisible();
  await expect(page.getByRole("button", { name: msg("common.pager.next") })).toBeDisabled();

  finished = finished.slice(0, -1);
  await page.route("/api/v1/torrents/delete", (route) => route.fulfill({ json: { removed: 1 } }));
  await row(page, "job-51").getByRole("button", { name: msg("queue.action.remove") }).click();
  await page.getByRole("alertdialog").getByRole("button", { name: msg("queue.action.remove") }).click();
  await expect(page.getByRole("row")).toHaveCount(51);
  await expect(row(page, "job-50")).toBeVisible();

  // A job that ends between the two requests is in both answers, and still one row. No row of it stays behind.
  const both = finished[0]!;
  running.push({ ...both, state: "publishing" });
  await expect(page.getByRole("row")).toHaveCount(50, { timeout: 10_000 });
  await expect(page.getByRole("row", { name: new RegExp(`^${both.name}\\b.*`) })).toHaveCount(1);
  running.pop();
  await expect(page.getByRole("row")).toHaveCount(51, { timeout: 10_000 });
  await expect(page.getByText(msg("torrents.state.publishing")).filter({ visible: true })).toHaveCount(0);
});
