// The test fixtures and page helpers of the browser tests.
//
// How a test finds things and waits:
//  1. `getByRole(role, { name })` and `getByLabel()` first. They also prove that assistive
//     technology can reach the element.
//  2. The text comes from the English catalog by message ID: `msg("auth.submit.setup")`. No
//     English literal in a selector or an assertion, except text the server writes and
//     values the test typed itself. Say which in a comment.
//  3. A message ID is a literal in the test source, never built at run time.
//  4. Scope first (a dialog, a named navigation), and use `{ exact: true }` for a label that
//     is the start of another one: many texts belong to more than one message.
//  5. Assert what the server holds through `api()`, not only what the screen shows.
//  6. `data-testid` only where no role and name can identify the element. Say why.
//  7. Never: CSS class selectors, XPath, `nth()` without a scope, `waitForTimeout`,
//     `networkidle` (the layout holds a live connection), `isVisible()` as a condition (it
//     does not wait), `page.request` (use `api()`).
//  8. After a navigation, wait for the final address before opening a menu: a redirect closes it.

import { type Page, expect } from "@playwright/test";
import type { components } from "../src/api/schema";
import { api, confined } from "./guard";
import { type Simulator, startSimulator } from "./debrid";
import { msg } from "./messages";
import { type Admin, type Build, type Server, startServer } from "./stack";

// `admin` is also the name the server gives the account when none is set. The setup spec types another name.
export const ADMIN: Admin = { username: "admin", password: "placeholder-e2e-admin" };

/** The shapes of the admin API, generated from the server's own description. */
export type Schemas = components["schemas"];

const DAY_MS = 86_400_000;
/** The longest a test may stay in quarantine. */
const QUARANTINE_DAYS = 14;

interface Fixtures {
  /** `false` starts a fresh install, which asks for the admin account. */
  account: boolean;
  /** Which server binary runs. Only the release smoke test changes it. */
  build: Build;
  /** `true` gives the server simulated debrid services, and the test `simulator` to steer them. */
  debrid: boolean;
  services: Simulator | null;
  simulator: Simulator;
  /** This test's own server, on an empty config folder inside the test's output folder. */
  server: Server;
  /** The page, in a browser context that is signed in as `ADMIN`. */
  signedIn: Page;
  quarantine: void;
}

export const test = confined.extend<Fixtures>({
  account: [true, { option: true }],
  build: ["debug", { option: true }],
  debrid: [false, { option: true }],

  services: [
    async ({ debrid }, use) => {
      const services = debrid ? await startSimulator() : null;
      await use(services);
      await services?.stop();
    },
    { timeout: 60_000 },
  ],

  simulator: async ({ services }, use) => {
    if (!services) throw new Error("a spec that steers the debrid services needs `test.use({ debrid: true })`");
    await use(services);
  },

  // A flaky test is fixed or put in quarantine, never retried until green. A quarantined test
  // carries two annotations: `issue` with the link and `quarantine-until` with the end date.
  // It is skipped until that date and fails after it.
  quarantine: [
    async ({}, use, testInfo) => {
      const until = testInfo.annotations.find((annotation) => annotation.type === "quarantine-until")?.description;
      if (until !== undefined) {
        const issue = testInfo.annotations.find((annotation) => annotation.type === "issue")?.description;
        const end = /^\d{4}-\d{2}-\d{2}$/.test(until) ? Date.parse(`${until}T23:59:59Z`) : Number.NaN;
        if (Number.isNaN(end) || !issue?.startsWith("https://github.com/infinidysk/infinidysk/issues/")) {
          throw new Error("a quarantined test needs `quarantine-until` as YYYY-MM-DD and `issue` as a link to its issue");
        }
        if (end < Date.now()) throw new Error(`the quarantine ended on ${until}: fix the test or delete it (${issue})`);
        if (end > Date.now() + (QUARANTINE_DAYS + 1) * DAY_MS) throw new Error(`a quarantine lasts at most ${QUARANTINE_DAYS} days`);
        testInfo.skip(true, `in quarantine until ${until}: ${issue}`);
      }
      await use();
    },
    { auto: true },
  ],

  server: [
    async ({ account, build, services }, use, testInfo) => {
      // The suite tests the debug build. A spec of the suite cannot switch itself to the release build.
      if (build !== "debug" && testInfo.project.name !== "release") throw new Error(`only the project "release" may run the build "${build}"`);
      const dir = testInfo.outputPath("server");
      const attachLog = () => testInfo.attach("server.log", { path: `${dir}/server.log`, contentType: "text/plain" });
      let server: Server;
      try {
        server = await startServer(dir, { admin: account ? ADMIN : undefined, build, debrid: services?.addresses });
      } catch (error) {
        await attachLog().catch(() => {});
        throw error;
      }
      await use(server);
      let problem: unknown;
      try {
        await server.stop();
      } catch (error) {
        problem = error;
      }
      if (problem || testInfo.status !== testInfo.expectedStatus) await attachLog();
      // A server that crashed or had to be killed fails the test.
      if (problem) throw problem;
    },
    // Longer than the limits in stack.ts, so a slow start is reported and cleaned up there.
    { timeout: 60_000 },
  ],

  // The browser may reach this test's server and nothing else (guard.ts).
  origin: async ({ server }, use) => {
    await use(server.url);
  },

  context: async ({ context, server, origin, sink, strays }, use) => {
    // `test.use({ origin })` in a spec would send the browser to another address.
    expect(origin, "a spec must not replace the origin").toBe(server.url);
    await use(context);
    expect(strays, "requests to another origin").toEqual([]);
    expect(sink.connections(), "connections that did not go to the test server").toBe(0);
  },

  page: async ({ page }, use) => {
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(error.message));
    // No transitions or animations: a colour is checked at rest, never half-way through a fade.
    await page.addInitScript(() => {
      const style = document.createElement("style");
      style.textContent = "*,*::before,*::after{transition:none!important;animation:none!important}";
      const add = () => (document.head ?? document.documentElement).append(style);
      if (document.readyState === "loading") document.addEventListener("DOMContentLoaded", add);
      else add();
    });
    await use(page);
    // An exception nobody caught is a defect, whatever the test was looking at.
    expect(errors, "uncaught exceptions in the page").toEqual([]);
  },

  signedIn: async ({ page }, use) => {
    const answer = await api(page).post("/api/v1/auth/login", { data: ADMIN });
    expect(answer.status, "signing in through the API").toBe(204);
    await use(page);
  },
});

export { api, expect };

/** Below the `lg` breakpoint the sidebar is gone: the navigation and the account menu sit in the top bar's menu. */
export const compact = (page: Page) => (page.viewportSize()?.width ?? 1280) < 1024;

/** Shows the main navigation. The top bar's menu closes on every navigation, so call this before each use. */
export async function openNavigation(page: Page): Promise<void> {
  if (compact(page)) await page.getByRole("button", { name: msg("layout.menu.open") }).click();
}

/** Opens the account menu, which holds the theme, the language and Sign out. */
export async function openAccountMenu(page: Page, user = ADMIN.username): Promise<void> {
  await openNavigation(page);
  await page.getByRole("button", { name: msg("layout.account.menu", { name: user }) }).click();
}

/**
 * The page has its heading and no loading placeholder is left. The two attribute selectors
 * are the UI's own loading markers (`Loading` in `ui/src/ui.tsx`, `Skeleton`), not styling.
 * Some panels load their own data after the page and say so in text only.
 */
export async function settled(page: Page): Promise<void> {
  await expect(page.getByRole("heading", { level: 1 })).toBeVisible();
  await expect(page.locator('[aria-busy="true"], [data-slot="skeleton"]')).toHaveCount(0);
  await expect(page.getByText(msg("common.loading"), { exact: true })).toHaveCount(0);
}

/** Who the server says this browser is. */
export async function authStatus(page: Page): Promise<Schemas["AuthStatus"]> {
  const answer = await api(page).get("/api/v1/auth");
  expect(answer.status).toBe(200);
  return answer.json();
}

/** The settings the server holds right now, read with the page's session. */
export async function savedSettings(page: Page): Promise<Schemas["SettingsView"]["settings"]> {
  const answer = await api(page).get("/api/v1/settings");
  expect(answer.status).toBe(200);
  return answer.json<Schemas["SettingsView"]>().settings;
}

/** Adds a magnet link through the API, in the session of the browser. */
export async function addMagnet(page: Page, account: string, magnet: string, downloads = false): Promise<Schemas["AddOutcome"]> {
  // The request below is relative to a page of the server.
  if (page.url() === "about:blank") await page.goto("/queue/torrents");
  return page.evaluate(
    async (fields) => {
      const form = new FormData();
      for (const [name, value] of Object.entries(fields)) form.append(name, value);
      return (await (await fetch("/api/v1/torrents", { method: "POST", body: form })).json())[0].outcome;
    },
    { account, magnet, downloads: String(downloads) },
  );
}
