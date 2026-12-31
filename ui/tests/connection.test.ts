import assert from "node:assert/strict";
import { test } from "node:test";
import { createConnection, PROBE_MS, PROBE_REQUEST_MS, STALE_MS, TICK_MS, whenBack } from "../src/connection.ts";

/** A connection on a clock the test moves, and a server that answers or not. */
function setup() {
  let now = 1_000_000;
  let answers = true;
  let probes = 0;
  let shown = 0;
  let delay = 0;
  const changes: string[] = [];
  const c = createConnection(() => now);
  c.subscribe(() => changes.push(c.get().state));
  const show = () => void (shown += 1);
  const requests: { due: number; settle: () => void }[] = [];
  /** Answers every request whose time has come. */
  const answer = () => {
    for (const request of requests.splice(0)) {
      if (request.due <= now) request.settle();
      else requests.push(request);
    }
  };
  const probe = () => {
    probes += 1;
    const request = new Promise<() => void>((done, refuse) => {
      requests.push({ due: now + delay, settle: () => (answers ? done(show) : refuse(new Error("refused"))) });
    });
    answer();
    return request;
  };
  return {
    c,
    changes,
    probe,
    show,
    probes: () => probes,
    /** How many answers of the server were put on screen. */
    shown: () => shown,
    now: () => now,
    server: (up: boolean) => void (answers = up),
    /** How long the server takes to answer. */
    slow: (ms: number) => void (delay = ms),
    /** Lets the clock run with a tick every second, and a sample every 2 s while `samples`. */
    async run(ms: number, samples = false) {
      for (let passed = TICK_MS; passed <= ms; passed += TICK_MS) {
        now += TICK_MS;
        if (samples && passed % 2000 === 0) c.heard();
        answer();
        c.tick(probe);
        await new Promise((done) => setImmediate(done));
      }
    },
    /** The page does not run at all, as in a tab that sleeps. */
    sleep: (ms: number) => void (now += ms),
  };
}

test("samples that arrive keep it live, without redrawing anything", async () => {
  const s = setup();
  await s.run(60_000, true);
  assert.equal(s.c.get().state, "live");
  assert.deepEqual(s.changes, []);
  assert.equal(s.probes(), 0);
});

test("a server that is gone goes stale first, then lost, and keeps the time of the last sample", async () => {
  const s = setup();
  await s.run(10_000, true);
  const last = s.now();
  s.server(false);
  await s.run(STALE_MS - TICK_MS);
  assert.equal(s.c.get().state, "live");
  await s.run(TICK_MS);
  assert.deepEqual(s.c.get(), { state: "stale", at: last });
  await s.run(PROBE_MS - STALE_MS);
  assert.deepEqual(s.c.get(), { state: "lost", at: last });
  await s.run(60_000);
  assert.deepEqual(s.c.get(), { state: "lost", at: last });
  assert.deepEqual(s.changes, ["stale", "lost"]);
  s.c.heard();
  assert.deepEqual(s.changes, ["stale", "lost", "live"]);
});

test("a server that answers while its samples are held back is not called lost, and its values are current", async () => {
  const s = setup();
  await s.run(PROBE_MS);
  assert.deepEqual(s.c.get(), { state: "polling", at: s.now() });
  await s.run(PROBE_MS);
  assert.deepEqual(s.c.get(), { state: "polling", at: s.now() });
  s.server(false);
  const last = s.now();
  await s.run(PROBE_MS);
  assert.deepEqual(s.c.get(), { state: "lost", at: last });
});

test("a tab that wakes up says that its values are old, but does not call the server lost", async () => {
  const s = setup();
  await s.run(10_000, true);
  s.server(false);
  s.sleep(3 * 3_600_000);
  await s.run(TICK_MS);
  assert.equal(s.c.get().state, "stale");
  assert.equal(s.probes(), 0);
  s.c.heard();
  assert.equal(s.c.get().state, "live");
});

test("a tab that wakes up while the page has to ask says that its values are old, until the next answer", async () => {
  const s = setup();
  await s.run(PROBE_MS);
  const last = s.now();
  assert.deepEqual(s.c.get(), { state: "polling", at: last });
  s.sleep(3 * 3_600_000);
  await s.run(TICK_MS);
  assert.deepEqual(s.c.get(), { state: "stale", at: last });
  await s.run(PROBE_MS);
  assert.equal(s.c.get().state, "polling");
});

test("a server that is slow to answer does not make the values old in between", async () => {
  const s = setup();
  s.slow(PROBE_REQUEST_MS);
  await s.run(PROBE_MS + PROBE_REQUEST_MS);
  s.changes.length = 0;
  await s.run(10 * PROBE_MS);
  assert.deepEqual([...new Set(s.changes)], ["polling"]);
});

test("asking by hand answers at once, and a sample that arrives meanwhile wins", async () => {
  const s = setup();
  s.server(false);
  await s.run(STALE_MS);
  await s.c.ask(s.probe);
  assert.equal(s.c.get().state, "lost");
  // Whether the older answer is a failure or a sample, the newer one from the stream stays.
  for (const late of [(refuse: (e: Error) => void) => refuse(new Error("refused")), undefined]) {
    let settle = () => {};
    const slow = s.c.ask(() => new Promise((done, refuse) => (settle = () => (late ? late(refuse) : done(s.show)))));
    s.c.heard();
    settle();
    await slow;
    assert.equal(s.c.get().state, "live");
    assert.equal(s.shown(), 0);
    await s.run(STALE_MS);
  }
  s.server(true);
  await s.c.ask(s.probe);
  assert.equal(s.shown(), 1);
});

test("the end of an outage is told once, whether a sample or an answer ends it", async () => {
  const s = setup();
  let back = 0;
  const stop = whenBack(s.c, () => (back += 1));
  await s.run(10_000, true);
  assert.equal(back, 0);
  s.server(false);
  await s.run(2 * PROBE_MS);
  assert.equal(s.c.get().state, "lost");
  // The stream is back before any request is.
  s.c.heard();
  assert.equal(back, 1);
  await s.run(2 * PROBE_MS);
  s.server(true);
  await s.run(3 * PROBE_MS);
  assert.equal(s.c.get().state, "polling");
  assert.equal(back, 2);
  stop();
  s.server(false);
  await s.run(2 * PROBE_MS);
  s.c.heard();
  assert.equal(back, 2);
});
