// The smoke test of the release build: `npx playwright test -c playwright.release.config.ts`.
//
// It is apart from the suite because the two need opposite things. The suite runs the debug
// binary, which reads `ui/dist` from disk. This test proves that a release binary serves the
// UI it embeds, so `ui/dist` must be gone while it runs. The CI job `release-check` is its
// user; the steps to run it by hand are in the spec.

import { defineConfig, devices } from "@playwright/test";
import suite from "./playwright.config";

export default defineConfig({
  ...suite,
  fullyParallel: false,
  workers: 1,
  projects: [
    {
      name: "release",
      use: { ...devices["Desktop Chrome"], viewport: { width: 1280, height: 800 } },
      testMatch: /release-smoke\.spec\.ts$/,
    },
  ],
});
