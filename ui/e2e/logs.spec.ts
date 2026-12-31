// Reading the logs while new entries arrive. The entries are faked, so the test knows them all.

import type { Page } from "@playwright/test";
import { type Schemas, expect, settled, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN } from "./routes";

const entry = (n: number): Schemas["Entry"] => ({ time: Date.UTC(2026, 0, 1, 12, 0, n), level: "info", target: "example", message: `entry ${n}`, fields: "", run: 1 });

/** Opens System with 60 entries. `arrive` adds more and lets the page ask for them. */
async function openLogs(page: Page) {
  let count = 60;
  await page.clock.install();
  await page.route("**/api/v1/logs?*", (route) => route.fulfill({ json: Array.from({ length: count }, (_, n) => entry(n + 1)) }));
  await page.goto(MAIN.system.path);
  await settled(page);
  return {
    row: (n: number) => page.getByRole("listitem").filter({ hasText: new RegExp(`entry ${n}\\b`) }),
    latest: page.getByRole("button", { name: msg("system.logs.latest") }),
    arrive: async (more: number) => {
      count += more;
      const answer = page.waitForResponse("**/api/v1/logs?*");
      await page.clock.runFor(3_100);
      await answer;
    },
  };
}

test("logs hold still while someone reads or selects them, and go on when asked", async ({ signedIn: page }) => {
  const { row, latest, arrive } = await openLogs(page);

  // At the top, new entries come in.
  await arrive(1);
  await expect(row(61)).toBeVisible();

  // Further down, the row stays where it is and keeps its selection.
  await row(30).scrollIntoViewIfNeeded();
  await expect(latest).toBeVisible();
  const before = await row(30).boundingBox();
  await row(30).getByText("entry 30").selectText();
  await arrive(5);
  await expect(page.getByText(msg("system.logs.new", { count: 5 }), { exact: true })).toBeVisible();
  expect(await row(30).boundingBox()).toEqual(before);
  expect(await page.evaluate(() => getSelection()?.toString())).toBe("entry 30");
  await expect(row(66)).toHaveCount(0);

  await latest.click();
  await expect(row(66)).toBeInViewport();
  await expect(latest).toHaveCount(0);

  // Pause does the same without scrolling.
  await page.getByRole("button", { name: msg("system.logs.pause") }).click();
  await arrive(2);
  await expect(page.getByText(msg("system.logs.new", { count: 2 }), { exact: true })).toBeVisible();
  await expect(row(68)).toHaveCount(0);
  await page.getByRole("button", { name: msg("system.logs.follow") }).click();
  await expect(row(68)).toBeVisible();
});

test("a filter that only new entries match leaves no list held that is not there", async ({ signedIn: page }) => {
  const { row, latest, arrive } = await openLogs(page);
  await page.getByRole("button", { name: msg("system.logs.pause") }).click();
  await arrive(1);
  await expect(page.getByText(msg("system.logs.new", { count: 1 }), { exact: true })).toBeVisible();
  const filter = page.getByRole("searchbox", { name: msg("system.logs.filter_label") });
  await filter.fill("entry 61");
  await expect(page.getByText(msg("system.logs.no_match"))).toBeVisible();

  await page.getByRole("button", { name: msg("system.logs.follow") }).click();
  await expect(row(61)).toBeVisible();
  await expect(latest).toHaveCount(0);

  // The list that comes back holds still again.
  await filter.clear();
  await row(30).scrollIntoViewIfNeeded();
  await expect(latest).toBeVisible();
  await arrive(1);
  await expect(row(62)).toHaveCount(0);
});
