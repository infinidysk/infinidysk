// The proof that a test's browser cannot reach a second origin (see guard.ts). It needs no
// infinidysk server: `home` stands in for the test server and `other` for any other address,
// for example a real install on this machine. Every test ends with `other` untouched.

import { type AddressInfo } from "node:net";
import { createServer, type Server } from "node:http";
import { expect } from "@playwright/test";
import { api, confined } from "./guard";

interface Listener {
  url: string;
  /** How many connections the listener accepted. */
  connections: () => number;
}

async function listen(server: Server): Promise<Listener & { close: () => Promise<void> }> {
  let count = 0;
  server.on("connection", () => {
    count += 1;
  });
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  const { port } = server.address() as AddressInfo;
  return {
    url: `http://127.0.0.1:${port}`,
    connections: () => count,
    close: () =>
      new Promise((done) => {
        server.close(() => done());
        server.closeAllConnections();
      }),
  };
}

const test = confined.extend<{ other: Listener; home: Listener }>({
  other: async ({}, use) => {
    const other = await listen(createServer((_request, answer) => answer.end("reached")));
    await use(other);
    await other.close();
  },

  // `/to-other/<path>` redirects to `other`, `/cookie` answers with the cookies it got, `/sign-in`
  // sets a cookie. Every other path is an empty page.
  home: async ({ other }, use) => {
    const home = await listen(
      createServer((request, answer) => {
        const path = request.url ?? "/";
        if (path.startsWith("/to-other/")) answer.writeHead(302, { location: `${other.url}/${path.slice("/to-other/".length)}` }).end();
        else if (path === "/cookie") answer.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify({ cookie: request.headers.cookie }));
        else if (path === "/sign-in") answer.writeHead(204, { "set-cookie": "session=placeholder-session; HttpOnly; SameSite=Strict; Path=/" }).end();
        else answer.writeHead(200, { "content-type": "text/html" }).end("<!doctype html><title>home</title>");
      }),
    );
    await use(home);
    await home.close();
  },

  origin: async ({ home }, use) => {
    await use(home.url);
  },
});

/** Runs in the page: how a `fetch` of `url` ended. */
const fetched = (url: string) =>
  fetch(url).then(
    () => "answered",
    () => "failed",
  );

/**
 * What the guard recorded. It waits: the browser reports a request in an event, and that
 * event can arrive after the page's own promise has settled.
 */
const recorded = (strays: string[]) => expect.poll(() => strays);

test.afterEach(async ({ other }) => {
  expect(other.connections(), "connections that reached the other origin").toBe(0);
  // The count is real: a request from outside the browser does reach the listener.
  expect(await (await fetch(other.url)).text()).toBe("reached");
  expect(other.connections()).toBe(1);
});

test("the browser reaches its own origin, and not through the sink", async ({ page, home, sink, strays }) => {
  await page.goto("/");
  await expect(page).toHaveTitle("home");
  expect(await page.evaluate(fetched, "/data")).toBe("answered");
  expect(home.connections()).toBeGreaterThan(0);
  expect(sink.connections()).toBe(0);
  expect(strays).toEqual([]);
});

// A redirect hop does not always reach the request event: Playwright can report it as a failure
// of the first request. The sink counts the connection before it closes it, so the count is the proof.
test("a page load that is redirected to another origin ends in the sink", async ({ page, sink }) => {
  await expect(page.goto("/to-other/page")).rejects.toThrow();
  expect(sink.connections()).toBeGreaterThan(0);
});

test("a fetch that is redirected to another origin ends in the sink", async ({ page, sink }) => {
  await page.goto("/");
  expect(await page.evaluate(fetched, "/to-other/data")).toBe("failed");
  expect(sink.connections()).toBeGreaterThan(0);
});

test("a fetch to another origin is stopped before it is sent", async ({ page, other, sink, strays }) => {
  await page.goto("/");
  expect(await page.evaluate(fetched, `${other.url}/data`)).toBe("failed");
  await recorded(strays).toEqual([`GET ${other.url}/data`]);
  expect(sink.connections()).toBe(0);
});

test("an image from another origin is stopped before it is asked for", async ({ page, other, sink, strays }) => {
  await page.goto("/");
  const loaded = await page.evaluate(
    (src) =>
      new Promise<boolean>((done) => {
        const image = new Image();
        image.onload = () => done(true);
        image.onerror = () => done(false);
        image.src = src;
      }),
    `${other.url}/pixel.png`,
  );
  expect(loaded).toBe(false);
  await recorded(strays).toEqual([`GET ${other.url}/pixel.png`]);
  expect(sink.connections()).toBe(0);
});

test("a WebSocket to another origin is closed without a connection", async ({ page, other, sink, strays }) => {
  await page.goto("/");
  const address = `${other.url.replace("http", "ws")}/socket`;
  const opened = await page.evaluate(
    (url) =>
      new Promise<boolean>((done) => {
        const socket = new WebSocket(url);
        socket.onopen = () => done(true);
        socket.onclose = () => done(false);
      }),
    address,
  );
  expect(opened).toBe(false);
  await recorded(strays).toEqual([`WebSocket ${address}`]);
  expect(sink.connections()).toBe(0);
});

test("the API helper reaches its own origin without the sink, with the browser's cookies", async ({ page, home, sink, strays }) => {
  await page.context().addCookies([{ name: "session", value: "placeholder-session", url: home.url }]);
  const answer = await api(page).get("/cookie");
  expect(answer.status).toBe(200);
  expect(answer.json()).toEqual({ cookie: "session=placeholder-session" });
  expect(sink.connections()).toBe(0);
  expect(strays).toEqual([]);
});

test("a cookie the API helper is given reaches the browser", async ({ page, home }) => {
  expect((await api(page).post("/sign-in")).status).toBe(204);
  expect(await page.context().cookies(home.url)).toMatchObject([{ name: "session", value: "placeholder-session", httpOnly: true, sameSite: "Strict" }]);
});

test("the API helper returns a redirect and does not follow it", async ({ page, other, sink, strays }) => {
  const answer = await api(page).get("/to-other/data");
  expect(answer.status).toBe(302);
  expect(answer.headers.location).toBe(`${other.url}/data`);
  expect(sink.connections()).toBe(0);
  expect(strays).toEqual([]);
});

test("the API helper takes a path, never an address", async ({ page, other }) => {
  await expect(api(page).get(`${other.url}/data`)).rejects.toThrow("not a path");
  const host = new URL(other.url).host;
  // The address parser reads a backslash as a slash and drops a tab.
  for (const path of [`//${host}/data`, `/\\${host}/data`, `/\t/${host}/data`, "data"]) {
    await expect(api(page).get(path)).rejects.toThrow("not a path");
  }
});

test("the browser's own request client ends in the sink, even for its own origin", async ({ page, sink }) => {
  // `page.request` follows redirects, so it must not get out. A spec that uses it fails on the
  // sink's count (fixtures.ts); specs use `api()`.
  await expect(page.request.get("/data")).rejects.toThrow();
  expect(sink.connections()).toBeGreaterThan(0);
});
