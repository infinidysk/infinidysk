// Reading the logs while new entries arrive. The entries are faked, so the test knows them all.

import type { Page } from "@playwright/test";
import { type Schemas, expect, settled, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN } from "./routes";

const entry = (n: number): Schemas["Entry"] => ({ time: Date.UTC(2026, 0, 1, 12, 0, n), level: "info", target: "example", message: `entry ${n}`, fields: "", run: 1 });

/** Like the server, the fake one sends only the newest entries. */
const WINDOW = 60;

/** Opens System with `count` entries. `arrive` adds more and lets the page ask for them. */
async function openLogs(page: Page, count = WINDOW) {
  await page.clock.install();
  await page.route("**/api/v1/logs?*", (route) => {
    const dropped = Math.max(0, count - WINDOW);
    return route.fulfill({ json: Array.from({ length: count - dropped }, (_, n) => entry(dropped + n + 1)) });
  });
  await page.goto(MAIN.system.path);
  await settled(page);
  return {
    row: (n: number) => page.getByRole("listitem").filter({ hasText: new RegExp(`entry ${n}\\b`) }),
    /** The bar that says how many entries came while the list holds. */
    news: (n: number) => page.getByText(msg("system.logs.new", { count: n }), { exact: true }),
    latest: page.getByRole("button", { name: msg("system.logs.latest") }),
    pause: page.getByRole("button", { name: msg("system.logs.pause") }),
    follow: page.getByRole("button", { name: msg("system.logs.follow") }),
    title: page.getByRole("heading", { name: msg("system.logs.title"), exact: true }),
    arrive: async (more: number) => {
      count += more;
      const answer = page.waitForResponse("**/api/v1/logs?*");
      await page.clock.runFor(3_100);
      await answer;
    },
  };
}

test("logs hold still while someone reads or selects them, and go on when asked", async ({ signedIn: page }) => {
  const { row, news, latest, pause, title, arrive } = await openLogs(page);

  // At the top, new entries come in.
  await arrive(1);
  await expect(row(61)).toBeVisible();

  // Further down, the row stays where it is and keeps its selection, also when the server no longer sends it.
  await row(30).scrollIntoViewIfNeeded();
  await expect(latest).toBeVisible();
  const before = await row(30).boundingBox();
  await row(30).getByText("entry 30").selectText();
  await arrive(40);
  await expect(news(40)).toBeVisible();
  expect(await row(30).boundingBox()).toEqual(before);
  expect(await page.evaluate(() => getSelection()?.toString())).toBe("entry 30");
  await expect(row(101)).toHaveCount(0);

  await latest.click();
  await expect(row(101)).toBeInViewport();
  await expect(row(30)).toHaveCount(0);
  await expect(latest).toHaveCount(0);

  // Pause does the same without scrolling. The button that ends it goes away, so the focus moves on.
  await pause.click();
  await arrive(2);
  await expect(news(2)).toBeVisible();
  await expect(row(103)).toHaveCount(0);
  await latest.press("Enter");
  await expect(row(103)).toBeVisible();
  await expect(title).toBeFocused();

  // Another level starts from the entries of now, also when it was open before. Only the level on screen asks for new ones.
  const [info, debug] = [msg("system.logs.level.info"), msg("system.logs.level.debug")].map((name) => page.getByRole("radio", { name, exact: true }));
  await debug!.click();
  await expect(debug!).toBeChecked();
  await info!.click();
  await arrive(1);
  await pause.click();
  await debug!.click();
  await expect(row(104)).toBeVisible();
});

test("a list that holds says what came, also while it has no entry to show", async ({ signedIn: page }) => {
  const { row, news, latest, pause, follow, title, arrive } = await openLogs(page, 0);
  await pause.click();
  await arrive(1);
  await expect(page.getByText(msg("system.logs.empty"))).toBeVisible();
  await expect(news(1)).toBeVisible();
  await follow.click();
  await expect(row(1)).toBeVisible();

  // Only an entry that came later matches the filter.
  await pause.click();
  await arrive(1);
  const filter = page.getByRole("searchbox", { name: msg("system.logs.filter_label") });
  await filter.fill("entry 2");
  await expect(page.getByText(msg("system.logs.no_match"))).toBeVisible();
  await expect(news(1)).toBeVisible();
  await latest.click();
  await expect(row(2)).toBeVisible();
  await expect(latest).toHaveCount(0);

  // Selected text holds the list too, also when the selection starts above it. "Follow" ends both.
  await filter.clear();
  await title.evaluate((from, to) => getSelection()!.setBaseAndExtent(from, 0, to!, 1), await row(1).elementHandle());
  await arrive(1);
  await expect(news(1)).toBeVisible();
  await expect(row(3)).toHaveCount(0);
  await pause.click();
  await follow.click();
  await expect(row(3)).toBeVisible();
});
