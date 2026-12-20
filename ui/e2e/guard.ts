// Keeps a test's browser on one origin. Nothing the browser does may reach another address:
// not a real server on this machine, not the network.
//
// A context route stops a request to another origin before it is sent. It does not see every
// request: the browser follows a redirect without asking the route again. So the context also
// gets a proxy that leads nowhere, the sink, and only the one origin goes around it.
// `guard.spec.ts` is the proof.

import { type BrowserContext, type Page, test as base, expect, request } from "@playwright/test";
import { type AddressInfo, createServer } from "node:net";

export interface Sink {
  /** The proxy address for the browser context. */
  proxy: string;
  /** How many connections reached the sink. */
  connections: () => number;
  close: () => Promise<void>;
}

/** A loopback listener that closes every connection and counts it. */
async function openSink(): Promise<Sink> {
  let count = 0;
  const server = createServer((socket) => {
    count += 1;
    socket.destroy();
  });
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  const { port } = server.address() as AddressInfo;
  return {
    proxy: `http://127.0.0.1:${port}`,
    connections: () => count,
    close: () => new Promise((done) => server.close(() => done())),
  };
}

/**
 * The context's proxy setting: everything goes to the sink but `origin`. `<-loopback>` is
 * named here because Chromium sends loopback addresses around a proxy unless it is told
 * not to, and what Playwright adds by itself can be turned off with a variable.
 */
const around = (sink: Sink, origin: string) => ({ server: sink.proxy, bypass: `<-loopback>,${new URL(origin).host}` });

/** The origin of each confined context, for `api()`. */
const origins = new WeakMap<BrowserContext, string>();

/** Stops every request of `context` that is not for `origin`, and records it in `strays`. */
async function confine(context: BrowserContext, origin: string, strays: string[]): Promise<void> {
  origins.set(context, origin);
  const host = new URL(origin).host;
  const elsewhere = (address: string) => {
    const url = new URL(address);
    return /^(https?|wss?):$/.test(url.protocol) && url.host !== host;
  };
  // Every request the browser reports. A redirect hop is not always reported; the sink counts it.
  context.on("request", (request) => {
    if (elsewhere(request.url())) strays.push(`${request.method()} ${request.url()}`);
  });
  await context.route("**/*", (route) => (elsewhere(route.request().url()) ? route.abort("blockedbyclient") : route.fallback()));
  await context.routeWebSocket(/.*/, (socket) => {
    if (!elsewhere(socket.url())) return void socket.connectToServer();
    strays.push(`WebSocket ${socket.url()}`);
    void socket.close();
  });
}

interface Confined {
  /** The one origin the browser may reach. The suite that extends this test sets it. */
  origin: string;
  /** Where everything else ends. */
  sink: Sink;
  /** What the browser reported sending to another origin. The sink's count is the complete record. */
  strays: string[];
}

/** A test whose browser context can reach `origin` and nothing else. */
export const confined = base.extend<Confined>({
  origin: async ({}, _use) => {
    throw new Error("the suite must set `origin`: the one address its browser may reach");
  },

  sink: async ({}, use) => {
    const sink = await openSink();
    await use(sink);
    await sink.close();
  },

  strays: async ({}, use) => {
    await use([]);
  },

  baseURL: async ({ origin }, use) => {
    await use(origin);
  },

  // Everything but `origin` goes to the sink.
  proxy: async ({ sink, origin }, use) => {
    await use(around(sink, origin));
  },

  context: async ({ context, origin, sink, strays, baseURL, proxy }, use) => {
    // `test.use({ baseURL })` or `test.use({ proxy })` in a spec would replace the two fixtures above.
    expect(baseURL, "a spec must not replace baseURL").toBe(origin);
    expect(proxy, "a spec must not replace the proxy").toEqual(around(sink, origin));
    await confine(context, origin, strays);
    await use(context);
  },
});

export interface Answer {
  status: number;
  headers: Record<string, string>;
  /** The body as text. */
  text: string;
  /** The body, read as JSON. */
  json: <T = unknown>() => T;
}

/**
 * The server's API with the page's session. It takes a path on the test's origin and follows
 * no redirect, so it cannot be sent elsewhere. Specs use this and never `page.request`: that
 * one goes through the context's proxy, so even a request to the test's origin ends in the sink.
 */
export function api(page: Page) {
  const send =
    (method: "get" | "post" | "patch") =>
    async (path: string, options: { data?: unknown } = {}): Promise<Answer> => {
      const context = page.context();
      const origin = origins.get(context);
      if (!origin) throw new Error("the page is not in a confined browser context");
      // Resolved the way the client resolves it: "//host" and "/\host" both name another host.
      if (!path.startsWith("/") || new URL(path, origin).origin !== origin) throw new Error(`"${path}" is not a path on the test's origin`);
      // A client of its own that starts with the browser's cookies. `proxy` is named so that the
      // test's own proxy setting, the sink, is not applied to it.
      const client = await request.newContext({ baseURL: origin, proxy: undefined, storageState: await context.storageState() });
      try {
        const answer = await client[method](path, { ...options, maxRedirects: 0 });
        const body = await answer.text();
        // The client started with the browser's cookies, so what it holds now is the browser's
        // new set: a sign-in adds the session cookie and a sign-out takes it away. An answer
        // that sets no cookie leaves the browser's alone, so an open page keeps its session.
        if ("set-cookie" in answer.headers()) {
          const { cookies } = await client.storageState();
          await context.clearCookies();
          await context.addCookies(cookies);
        }
        return { status: answer.status(), headers: answer.headers(), text: body, json: () => JSON.parse(body) };
      } finally {
        await client.dispose();
      }
    };
  return { get: send("get"), post: send("post"), patch: send("patch") };
}
