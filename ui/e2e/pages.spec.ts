// Runs the regression pages in `ui/tests/*.html`. A page renders real components with faked
// answers and writes `PASS` or `FAIL: <reason>` into `#result`. The pages import source files,
// so a Vite dev server serves them. A new page is found here without an edit.

import { readdirSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { expect } from "@playwright/test";
import { createServer } from "vite";
import { confined } from "./guard";

const ui = fileURLToPath(new URL("..", import.meta.url));
const PAGES = readdirSync(`${ui}/tests`)
  .filter((name) => name.endsWith(".html"))
  .sort();
/** The slowest page needs about 8 s. */
const PAGE_MS = 30_000;
/** `vite.config.ts` passes these paths on to a backend. A test page fakes its answers and must never ask one. */
const BACKEND = /^\/(api|view|auth\/oidc)(\/|$)/;

interface Vite {
  url: string;
  /** The proxy setting the server ended up with. */
  proxy: unknown;
}

const test = confined.extend<{ log: string[] }, { vite: Vite }>({
  // The server runs inside the worker, so no process can stay behind.
  vite: [
    async ({}, use) => {
      let proxy: unknown = "not resolved";
      const server = await createServer({
        root: ui,
        // Its own cache, so a running `npm run dev` is not disturbed.
        cacheDir: `${ui}/node_modules/.vite-pages`,
        logLevel: "error",
        clearScreen: false,
        server: { host: "127.0.0.1", port: 0, strictPort: true, open: false, hmr: false, watch: null },
        plugins: [
          {
            name: "no-backend-proxy",
            config(config) {
              if (config.server) config.server.proxy = undefined;
            },
            configResolved(resolved) {
              proxy = resolved.server.proxy;
            },
          },
        ],
      });
      await server.listen();
      const address = server.httpServer?.address();
      if (!address || typeof address === "string") throw new Error("the Vite server has no port");
      await use({ url: `http://127.0.0.1:${address.port}`, proxy });
      await server.close();
    },
    { scope: "worker", timeout: 60_000 },
  ],

  // The browser may reach the Vite server and nothing else (guard.ts).
  origin: async ({ vite }, use) => {
    await use(vite.url);
  },

  context: async ({ context, sink, strays }, use) => {
    await context.route(
      (url) => BACKEND.test(url.pathname),
      (route) => {
        strays.push(`${route.request().method()} ${route.request().url()}`);
        return route.abort("blockedbyclient");
      },
    );
    await use(context);
    expect(strays, "requests to a backend path or to another origin").toEqual([]);
    expect(sink.connections(), "connections that did not go to the Vite server").toBe(0);
  },

  // What the browser said while the page ran, for the report of a failed page. A console error does
  // not fail a page by itself: a page may cause one on purpose.
  log: async ({ page }, use, testInfo) => {
    const log: string[] = [];
    page.on("pageerror", (error) => log.push(`page error: ${error.message}`));
    page.on("console", (message) => {
      if (message.type() === "error") log.push(`console error: ${message.text()}`);
    });
    page.on("requestfailed", (request) => log.push(`request failed: ${request.url()} ${request.failure()?.errorText ?? ""}`));
    await use(log);
    if (testInfo.status !== testInfo.expectedStatus) await testInfo.attach("page-log", { body: log.join("\n") || "(empty)", contentType: "text/plain" });
  },
});

test.describe.configure({ timeout: 45_000 });

test("there are regression pages, and their server has no proxy to a backend", async ({ vite }) => {
  expect(PAGES.length).toBeGreaterThan(0);
  expect(vite.proxy).toBeUndefined();
});

for (const name of PAGES) {
  // `log` is asked for so that a failed page gets its log. Only `#result` decides.
  test(name, async ({ page, log: _log }) => {
    await page.goto(`/tests/${name}`);
    const result = page.locator("#result");
    await expect(result, `${name} did not finish in ${PAGE_MS / 1000} s: #result still reads "Running"`).not.toHaveText("Running", { timeout: PAGE_MS });
    await expect(result, `${name} reported a failure in #result`).toHaveText("PASS");
  });
}
