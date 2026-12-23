// One test of the release build: the binary serves the UI it embeds, with no `ui/dist` on
// disk, and the setup page renders. Everything else is tested on the debug build.
//
// By hand, from the repository root (the subshell puts `ui/dist` back on any exit):
//
//   (cd ui && npm run build)
//   cargo build --profile ci-release --locked -p infinidysk
//   (
//     set -eu
//     keep=$(mktemp -d)
//     trap 'rm -rf ui/dist; mv "$keep/dist" ui/dist; rmdir "$keep"' EXIT
//     mv ui/dist "$keep/dist"
//     (cd ui && npx playwright test -c playwright.release.config.ts)
//   )

import { existsSync } from "node:fs";
import { api, expect, test } from "./fixtures";
import { msg, msgText } from "./messages";
import { UI_DIST } from "./stack";

test.use({ build: "release-copy", account: false });

test("the release binary serves the UI it embeds, and the setup page renders", async ({ page }) => {
  // A release build embeds `ui/dist` when it is compiled. With the folder gone, a page can only come from the binary.
  expect(existsSync(UI_DIST), "the smoke test proves the embedded copy; move ui/dist away first").toBe(false);

  const index = await api(page).get("/");
  expect(index.status).toBe(200);
  // `crates/infinidysk/build.rs` writes this page when the binary is built without a UI build.
  expect(index.text, "this binary embeds the placeholder page; build the UI before the release build").not.toContain("This build has no web UI");
  const script = /<script type="module"[^>]* src="(\/[^"]+)"/.exec(index.text)?.[1];
  const styles = /<link rel="stylesheet"[^>]* href="(\/[^"]+)"/.exec(index.text)?.[1];
  expect(script, "the page names its script").toBeTruthy();
  expect(styles, "the page names its style sheet").toBeTruthy();

  // A visible form does not prove the style sheet: an unstyled form is visible too.
  for (const [path, type] of [
    [script!, /javascript/],
    [styles!, /^text\/css/],
  ] as const) {
    const asset = await api(page).get(path);
    expect(asset.status, path).toBe(200);
    expect(asset.headers["content-type"], path).toMatch(type);
    expect(asset.text.length, path).toBeGreaterThan(0);
  }

  // The embedded script runs: it draws the setup form of a fresh install.
  await page.goto("/");
  await expect(page.getByRole("heading", { level: 1, name: msgText("auth.title.setup").trim() })).toBeVisible();
  await expect(page.getByLabel(msg("auth.password"), { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: msg("auth.submit.setup") })).toBeVisible();
});
