import type { Page } from "@playwright/test";
import { TOKENS } from "./debrid";
import { type Schemas, api, expect, settled, test } from "./fixtures";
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
/** Both layouts hold the status; one shows at each width. */
const status = (page: Page, name: string, key: string) => row(page, name).getByText(msg(key), { exact: true }).filter({ visible: true });
const files = (name: string) => ({ name, files: [{ path: "one.mkv", size: 3_000_000 }, { path: "notes/two.mkv", size: 2_000_000 }] });

test("a Usenet-only install has no Torrents tab", async ({ signedIn: page }) => {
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
  // A name as short as this one takes the name of its folder.
  const file_sheet = page.getByRole("dialog", { name: "by-link.mkv" });
  await expect(file_sheet).toContainText("/content/uncategorized/by-link/notes/by-link.mkv");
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

  // The token stops working: the file says why it cannot be played, and how to go on.
  await simulator.run("torbox", "revoke_token");
  expect((await api(page).post(`/api/v1/debrid/accounts/${ACCOUNT}/reconnect`)).status).toBe(409);
  await expect(file_sheet.getByText(msg("explorer.hosted.down", { name: "Main account" }))).toBeVisible();
  await simulator.run("torbox", { log_in: { token: TOKENS.torbox, user_id: 1 } });
  await file_sheet.getByRole("button", { name: msg("debrid.reconnect") }).click();
  await expect(file_sheet.getByText(msg("explorer.hosted.down", { name: "Main account" }))).toHaveCount(0);
});

test("a running torrent shows its progress, and only its own pause holds it", async ({ signedIn: page, simulator }) => {
  const pack = await simulator.pack({ name: "slow", files: [{ path: "one.mkv", size: 50_000_000 }] });
  await simulator.run("torbox", { hold: { hash: pack.hash, supply: { download: { rate: 500_000 } } } });
  await connect(page);
  await page.goto(PATH);
  await page.getByRole("button", { name: msg("torrents.pause_all") }).click();
  await expect(page.getByText(msg("torrents.paused.title"))).toBeVisible();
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
  const progress = row(page, "slow").getByRole("progressbar", { name: msg("torrents.progress") }).filter({ visible: true });
  await expect(progress).toBeVisible({ timeout: 15_000 });

  await row(page, "slow").getByRole("button", { name: msg("queue.action.pause") }).click();
  await expect(status(page, "slow", "queue.status.paused")).toBeVisible();
  expect((await jobs(page, "active"))[0]).toMatchObject({ name: "slow", paused: true, downloads: true });
  await row(page, "slow").getByRole("button", { name: msg("queue.action.resume") }).click();
  await expect(progress).toBeVisible();

  await row(page, "slow").getByRole("button", { name: msg("common.more_actions", { name: "slow" }) }).click();
  await page.getByRole("menuitem", { name: msg("queue.action.remove") }).click();
  const confirm = page.getByRole("alertdialog", { name: msg("torrents.remove.title") });
  await expect(confirm).toContainText(msg("torrents.remove.running", { service: "TorBox" }));
  await confirm.getByRole("button", { name: msg("queue.action.remove") }).click();
  await expect(page.getByText(msg("torrents.empty.title"))).toBeVisible();
  expect(await jobs(page, "active")).toEqual([]);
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

test("an install without Usenet counts what comes from debrid, apart from providers", async ({ signedIn: page, simulator }) => {
  const pack = await simulator.pack({ name: "played", files: [{ path: "played.mkv", size: 4_000_000 }] });
  await connect(page);
  const form = { account: ACCOUNT, magnet: pack.magnet };
  await page.goto(MAIN.overview.path);
  // Any page of the server can add it: the browser holds the session.
  const outcome = await page.evaluate(async (fields) => {
    const body = new FormData();
    for (const [name, value] of Object.entries(fields)) body.append(name, value);
    return (await (await fetch("/api/v1/torrents", { method: "POST", body })).json())[0].outcome;
  }, form);
  expect(outcome).toBe("added");
  await expect.poll(async () => (await jobs(page, "finished"))[0]?.state).toBe("completed");
  const [file] = (await api(page).get("/api/v1/files?kind=torrent_file")).json<Schemas["FilePage"]>().entries;
  const { url } = (await api(page).post("/api/v1/links", { data: { path: file!.path } })).json<Schemas["LinkView"]>();
  expect(await page.evaluate(async (link) => (await (await fetch(link)).arrayBuffer()).byteLength, url)).toBe(4_000_000);

  await page.goto(MAIN.overview.path);
  await settled(page);
  const main = page.getByRole("main");
  await expect(main.getByText(msg("overview.now.from_debrid"))).toBeVisible();
  for (const usenet of ["overview.now.article_memory", "overview.totals.misses", "overview.activity.title"]) {
    await expect(main.getByText(msg(usenet), { exact: true })).toHaveCount(0);
  }
  await expect(page.getByRole("heading", { name: msg("overview.start.title") })).toHaveCount(0);

  await page.goto(MAIN.stats.path);
  await settled(page);
  const account = main.getByRole("table").filter({ hasText: msg("stats.debrid.received") }).getByRole("row", { name: /Main account/ });
  await expect(account).toContainText("TorBox");
  // At least the whole file came from the service.
  const { usage } = (await api(page).get("/api/v1/debrid/accounts")).json<Schemas["DebridAccountView"][]>()[0]!;
  expect(usage.fetched_bytes).toBeGreaterThanOrEqual(4_000_000);
  expect(usage.served_bytes).toBeGreaterThanOrEqual(4_000_000);
});

test("running and finished torrents page as one list, which stays in view when it gets shorter", async ({ signedIn: page }) => {
  await connect(page);
  const job = (n: number, state: Schemas["TorrentState"]): Schemas["TorrentJobView"] => ({
    id: `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`,
    name: `job-${n}`,
    category: "tv",
    state,
    paused: false,
    refused: false,
    attempts: 0,
    added_by: "person",
    downloads: false,
    total_bytes: 1_000_000,
    done_bytes: 0,
    speed_bps: 0,
    seeds: 0,
    checked_files: 0,
    files_to_check: 0,
    created_at: Date.now() - n * 1000,
  });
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
});
