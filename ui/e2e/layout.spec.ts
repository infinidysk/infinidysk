import { expect, openNavigation, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN, PAGES, SETTINGS, type Route, arrived, overflow } from "./routes";

// Each entry of the main navigation and where it ends up. Settings opens its first category.
const DESTINATIONS: [string, Route][] = [
  ["layout.nav.queue", MAIN.queue],
  ["layout.nav.explorer", MAIN.explorer],
  ["layout.nav.health", MAIN.health],
  ["layout.nav.stats", MAIN.stats],
  ["layout.nav.system", MAIN.system],
  ["layout.nav.settings", SETTINGS[0]!],
  ["layout.nav.overview", MAIN.overview],
];

test("the main navigation reaches every page", async ({ signedIn: page }) => {
  await page.goto(MAIN.overview.path);
  await arrived(page, MAIN.overview);
  for (const [entry, route] of DESTINATIONS) {
    await openNavigation(page);
    await page.getByRole("navigation", { name: msg("layout.main_nav") }).getByRole("link", { name: msg(entry), exact: true }).click();
    // The final address, after any redirect: the top bar's menu closes on every navigation.
    await arrived(page, route);
  }
});

test("the Settings navigation lists every category of the page table and opens one", async ({ signedIn: page }) => {
  const [first, second] = [SETTINGS[0]!, SETTINGS[1]!];
  const names = SETTINGS.map((route) => msg(route.section!));
  await page.goto(first.path);
  await arrived(page, first);
  // Below the `md` breakpoint the categories are a picker, from it on a list of links.
  if ((page.viewportSize()?.width ?? 1280) < 768) {
    await page.getByRole("combobox", { name: msg("settings.nav.category") }).click();
    await expect(page.getByRole("option")).toHaveText(names);
    await page.getByRole("option", { name: names[1], exact: true }).click();
  } else {
    const categories = page.getByRole("navigation", { name: msg("settings.title") });
    const links = categories.getByRole("link");
    await expect(links).toHaveText(names);
    expect(await links.evaluateAll((all) => all.map((link) => link.getAttribute("href")))).toEqual(SETTINGS.map((route) => route.path));
    await categories.getByRole("link", { name: names[1], exact: true }).click();
  }
  await arrived(page, second);
});

// DESIGN.md › Responsive Behavior names 768px as the width where the layout changes. The
// accessibility walk checks the widths of the two projects; this one checks the third.
test.describe("at 768px", () => {
  test.use({ viewport: { width: 768, height: 1024 } });
  test.skip(({ isMobile }) => isMobile, "the desktop project checks this width");

  test("no page scrolls sideways", async ({ signedIn: page }) => {
    test.setTimeout(120_000);
    const wide: string[] = [];
    for (const route of PAGES) {
      await page.goto(route.path);
      await arrived(page, route);
      const pixels = await overflow(page);
      if (pixels > 0) wide.push(`${route.path}: ${pixels}px`);
    }
    expect(wide).toEqual([]);
  });
});
