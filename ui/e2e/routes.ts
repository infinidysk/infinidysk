// The pages a signed-in admin can open: the six of the sidebar and every Settings category.
// The message IDs are literals, so a renamed key fails here with its name. `layout.spec.ts`
// compares the Settings rows with the navigation the UI shows, so a new category fails until
// it gets a row.

import { type Page, expect } from "@playwright/test";
import { msg } from "./messages";
import { settled } from "./fixtures";

export interface Route {
  path: string;
  /** The message ID of the page's heading. */
  title: string;
  /** A Settings category: the message ID of its own heading, under the page's. */
  section?: string;
  /** The message ID of a button that the page draws only once its data is in, for a page with no loading marker. */
  ready?: string;
}

export const MAIN = {
  overview: { path: "/overview", title: "overview.title" },
  queue: { path: "/queue", title: "queue.title" },
  explorer: { path: "/explorer", title: "explorer.title" },
  health: { path: "/health", title: "health.title" },
  stats: { path: "/stats", title: "stats.title" },
  system: { path: "/system", title: "system.title" },
} satisfies Record<string, Route>;

/** In the order of the Settings navigation. */
export const SETTINGS: Route[] = [
  { path: "/settings/providers", title: "settings.title", section: "settings.category.providers.title" },
  { path: "/settings/debrid", title: "settings.title", section: "settings.category.debrid.title" },
  { path: "/settings/webdav", title: "settings.title", section: "settings.category.webdav.title" },
  { path: "/settings/mount", title: "settings.title", section: "settings.category.mount.title" },
  { path: "/settings/performance", title: "settings.title", section: "settings.category.performance.title" },
  { path: "/settings/arr", title: "settings.title", section: "settings.category.arr.title" },
  { path: "/settings/library", title: "settings.title", section: "settings.category.library.title" },
  { path: "/settings/imports", title: "settings.title", section: "settings.category.imports.title" },
  { path: "/settings/health", title: "settings.title", section: "settings.category.health.title" },
  { path: "/settings/download-client", title: "settings.title", section: "settings.category.download_client.title" },
  { path: "/settings/notifications", title: "settings.title", section: "settings.category.notifications.title" },
  { path: "/settings/access", title: "settings.title", section: "settings.category.access.title" },
  { path: "/settings/network", title: "settings.title", section: "settings.category.network.title" },
  { path: "/settings/database", title: "settings.title", section: "settings.category.database.title" },
  { path: "/settings/backups", title: "settings.title", section: "settings.category.backups.title" },
  // The job list is empty until the maintenance answer is in. Every job card has a Run now button.
  { path: "/settings/maintenance", title: "settings.title", section: "settings.category.maintenance.title", ready: "maintenance.job.run_now" },
  { path: "/settings/experiments", title: "settings.title", section: "settings.category.experiments.title" },
];

export const PAGES: Route[] = [...Object.values(MAIN), ...SETTINGS];

/**
 * The browser is on `route` and the page is drawn: the final address, the page's own
 * headings, no loading placeholder. An unknown Settings category redirects to the first
 * one, so a check that skips this can pass on the wrong page.
 */
export async function arrived(page: Page, route: Route): Promise<void> {
  await expect(page).toHaveURL(route.path);
  await expect(page.getByRole("heading", { level: 1, name: msg(route.title), exact: true })).toBeVisible();
  if (route.section) await expect(page.getByRole("heading", { level: 2, name: msg(route.section), exact: true })).toBeVisible();
  if (route.ready) await expect(page.getByRole("button", { name: msg(route.ready), exact: true }).first()).toBeVisible();
  await settled(page);
}

/** How many pixels the page is wider than the window. DESIGN.md › Responsive Behavior: no page scrolls sideways. */
export function overflow(page: Page): Promise<number> {
  return page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
}
