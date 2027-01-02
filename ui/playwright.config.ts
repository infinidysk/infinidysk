// Browser tests of the admin UI against the real server. The tests are in `e2e/`; their rules
// are at the top of `e2e/fixtures.ts`.
//
//   npm run e2e                    builds the UI, the debug server and the simulated debrid services, then runs every test
//   npx playwright test <filter>   runs without building
//   npx playwright test --project=pages --grep 'restore\.html'   one regression page
//
// Once per Playwright version: `npx playwright install chromium`. No test needs FUSE, a Usenet
// provider or a database server. One run per checkout at a time: a run clears the output
// folder of the run before it.

import { defineConfig, devices } from "@playwright/test";

const ci = !!process.env.CI;

export default defineConfig({
  testDir: "./e2e",
  // Every test has its own server, so tests never share state and can run side by side.
  fullyParallel: true,
  forbidOnly: ci,
  // One retry in CI tells a flaky test from a broken one. A flaky test still fails the run.
  retries: ci ? 1 : 0,
  failOnFlakyTests: ci,
  workers: ci ? 2 : undefined,
  timeout: 30_000,
  expect: { timeout: 5_000 },
  // Only a failed test keeps its folder: trace, server.log and database.
  preserveOutput: "failures-only",
  reporter: ci ? [["github"], ["list"], ["html", { open: "never" }]] : [["list"]],
  use: {
    // English text, one time zone and no motion, whatever the machine is set to.
    locale: "en-US",
    timezoneId: "UTC",
    colorScheme: "light",
    reducedMotion: "reduce",
    serviceWorkers: "block",
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },
  projects: [
    {
      name: "desktop",
      use: { ...devices["Desktop Chrome"], viewport: { width: 1280, height: 800 } },
      testIgnore: /(pages|release-smoke)\.spec\.ts$/,
    },
    {
      name: "mobile",
      // DESIGN.md › Responsive Behavior: every page works at 360px wide.
      use: { ...devices["Pixel 7"], viewport: { width: 360, height: 800 } },
      // The proof of the guard does not depend on the viewport.
      testIgnore: /(guard|pages|release-smoke)\.spec\.ts$/,
    },
    {
      // The regression pages in `tests/*.html`, served by a Vite dev server. They need no server binary
      // and no UI build: `npx playwright test --project=pages`.
      name: "pages",
      use: { ...devices["Desktop Chrome"], viewport: { width: 1280, height: 800 } },
      testMatch: /pages\.spec\.ts$/,
      // One worker, so one Vite server.
      fullyParallel: false,
    },
  ],
});
