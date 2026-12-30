import AxeBuilder from "@axe-core/playwright";
import type { Page } from "@playwright/test";
import { ADMIN, compact, expect, openAccountMenu, test } from "./fixtures";
import { msg } from "./messages";
import { PAGES, arrived, overflow } from "./routes";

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
