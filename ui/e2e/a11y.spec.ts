import AxeBuilder from "@axe-core/playwright";
import type { Page } from "@playwright/test";
import { TOKENS } from "./debrid";
import { ADMIN, type Schemas, addMagnet, api, compact, expect, openAccountMenu, settled, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN, PAGES, arrived, overflow } from "./routes";

// "Detectable": axe finds only a part of WCAG. DESIGN.md › Accessibility stays the rule.
// There is no list of known findings. A new finding fails the run.

const SCHEMES = ["light", "dark"] as const;
type Scheme = (typeof SCHEMES)[number];

/** Shows the page in `scheme`, the way a browser set to that scheme does. */
async function useScheme(page: Page, scheme: Scheme): Promise<void> {
  await page.emulateMedia({ colorScheme: scheme });
}

/** The theme is applied: `ui/src/theme.ts` marks the dark theme with this class on the root element. */
async function expectScheme(page: Page, scheme: Scheme): Promise<void> {
  const root = page.locator("html");
  if (scheme === "dark") await expect(root).toHaveClass(/(^|\s)dark(\s|$)/);
  else await expect(root).not.toHaveClass(/(^|\s)dark(\s|$)/);
}

/** What is wrong with the page as it is drawn now, one line per finding: axe's WCAG 2.1 A and AA rules, and the width. */
async function findings(page: Page): Promise<string[]> {
  const lines: string[] = [];
  const pixels = await overflow(page);
  if (pixels > 0) lines.push(`the page scrolls sideways by ${pixels}px`);
  const result = await new AxeBuilder({ page }).withTags(["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"]).analyze();
  for (const violation of result.violations) {
    const targets = violation.nodes.map((node) => node.target.join(" "));
    lines.push(`${violation.id}: ${violation.help} [${targets.length}] ${targets.slice(0, 3).join(" | ")}`);
  }
  return lines;
}

test.describe("a fresh install", () => {
  test.use({ account: false });
  for (const scheme of SCHEMES) {
    test(`the setup page has no detectable accessibility violations (${scheme})`, async ({ page }) => {
      await useScheme(page, scheme);
      await page.goto("/");
      await expect(page.getByRole("button", { name: msg("auth.submit.setup") })).toBeVisible();
      await expectScheme(page, scheme);
      expect(await findings(page)).toEqual([]);
    });
  }
});

for (const scheme of SCHEMES) {
  test(`the sign-in page has no detectable accessibility violations (${scheme})`, async ({ page }) => {
    await useScheme(page, scheme);
    await page.goto("/");
    await expect(page.getByRole("button", { name: msg("auth.submit.sign_in") })).toBeVisible();
    await expectScheme(page, scheme);
    expect(await findings(page)).toEqual([]);
  });

  test(`the signed-in pages have no detectable accessibility violations (${scheme})`, async ({ signedIn: page }) => {
    // One test walks every page; a slow runner needs more than the default 30 s.
    test.setTimeout(120_000);
    await useScheme(page, scheme);
    const found: Record<string, string[]> = {};
    const check = async (what: string) => {
      const lines = await findings(page);
      if (lines.length > 0) found[what] = lines;
    };
    for (const route of PAGES) {
      await page.goto(route.path);
      await arrived(page, route);
      await expectScheme(page, scheme);
      // A page that failed to load its data would have little to check.
      await expect(page.getByRole("main").getByRole("alert")).toHaveCount(0);
      await check(route.path);
    }
    // The last page is a settings page.
    await page.getByRole("button", { name: msg("settings.search.button") }).click();
    await expect(page.getByRole("option").first()).toBeVisible();
    await check("the open settings search");
    await page.keyboard.press("Escape");
    // On a narrow window the navigation, the version link and the account button are in the top bar's menu.
    await openAccountMenu(page);
    await expect(page.getByRole("menu")).toBeVisible();
    await check("the open account menu");
    await page.keyboard.press("Escape");
    await expect(page.getByRole("menu")).toHaveCount(0);
    await expect(page.getByRole("button", { name: msg("layout.account.menu", { name: ADMIN.username }) })).toBeFocused();
    if (compact(page)) {
      await expect(page.getByRole("navigation", { name: msg("layout.main_nav") })).toBeVisible();
      await check("the open navigation menu");
    }
    expect(found).toEqual({});
  });
}

test.describe("an install with a debrid account", () => {
  test.use({ debrid: true });
  for (const scheme of SCHEMES) {
    test(`the torrent pages have no detectable accessibility violations (${scheme})`, async ({ signedIn: page, simulator }) => {
      test.setTimeout(120_000);
      await useScheme(page, scheme);
      const found: Record<string, string[]> = {};
      const check = async (what: string) => {
        const lines = await findings(page);
        if (lines.length > 0) found[what] = lines;
      };
      const account = "00000000-0000-4000-8000-000000000001";
      const login = { id: "00000000-0000-4000-8000-000000000002", name: "Sonarr", username: "sonarr", account, downloads: null };
      for (const changes of [
        { debrid: { accounts: [{ id: account, name: "Main account", service: "torbox", token: TOKENS.torbox }] } },
        { torrents: { clients: [login] } },
      ]) {
        const { revision } = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
        expect((await api(page).patch("/api/v1/settings", { data: { revision, changes } })).status).toBe(200);
      }
      // One of each: in the library, refused, downloading and waiting.
      const pack = (name: string) => simulator.pack({ name, files: [{ path: "one.mkv", size: 50_000_000 }] });
      const [cached, refused, running, waiting] = [await pack("cached"), await pack("refused"), await pack("running"), await pack("held")];
      for (const { hash } of [refused, running]) await simulator.run("torbox", { hold: { hash, supply: { download: { rate: 100_000 } } } });
      expect(await addMagnet(page, account, cached.magnet)).toBe("added");
      expect(await addMagnet(page, account, refused.magnet)).toBe("refused");
      expect(await addMagnet(page, account, running.magnet, true)).toBe("added");
      const job = async (name: string) => (await api(page).get(`/api/v1/torrents?search=${name}`)).json<Schemas["TorrentPage"]>().torrents[0]!;
      await expect.poll(async () => (await api(page).get("/api/v1/files?kind=torrent_file")).json<Schemas["FilePage"]>().total).toBe(1);
      const [file] = (await api(page).get("/api/v1/files?kind=torrent_file")).json<Schemas["FilePage"]>().entries;
      await simulator.run("torbox", { file_fault: { when: "always", fault: { wrong_total: 7 } } });
      await api(page).post(`/api/v1/files/${file!.item_id}/check-access`);

      await page.goto("/queue/torrents");
      await settled(page);
      await expect(page.getByRole("progressbar").filter({ visible: true })).toBeVisible();
      await expectScheme(page, scheme);
      await check("the running and finished torrents");
      expect((await job("running")).state).toBe("downloading");
      await page.getByRole("button", { name: msg("torrents.pause_all") }).click();
      await expect(page.getByText(msg("torrents.paused.title"), { exact: true })).toBeVisible();
      expect(await addMagnet(page, account, waiting.magnet)).toBe("added");
      await expect(page.getByRole("button", { name: "All torrents are paused." }).first()).toBeVisible();
      await check("the paused torrents");
      await page.getByRole("row").filter({ hasText: "held" }).getByRole("button", { name: "All torrents are paused." }).click();
      await expect(page.getByRole("dialog", { name: "held" })).toContainText("All torrents are paused.");
      await check("the details of a torrent");
      await page.keyboard.press("Escape");
      await page.getByRole("button", { name: msg("torrents.add.button") }).first().click();
      await expect(page.getByRole("dialog", { name: msg("torrents.add.title") })).toBeVisible();
      await check("adding torrents");

      await page.goto(MAIN.health.path);
      await settled(page);
      await expect(page.getByRole("button", { name: msg("hosted.check.button") })).toBeVisible();
      await check("Health");
      await page.goto(`/explorer?item=${file!.item_id}`);
      await expect(page.getByRole("button", { name: msg("hosted.check.button") })).toBeVisible();
      await check("a torrent file");
      for (const path of ["/overview", "/stats", "/settings/debrid", "/settings/download-client"]) {
        await page.goto(path);
        await settled(page);
        await check(path);
      }
      expect(found).toEqual({});
    });
  }
});
