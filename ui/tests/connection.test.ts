import assert from "node:assert/strict";
import { test } from "node:test";
import { createConnection, PROBE_MS, STALE_MS, TICK_MS } from "../src/connection.ts";

/** A connection on a clock the test moves, and a server that answers or not. */
function setup() {
  let now = 1_000_000;
  let answers = true;
  let probes = 0;
  const changes: string[] = [];
  const c = createConnection(() => now);
  c.subscribe(() => changes.push(c.get().state));
  const probe = async () => {
    probes += 1;
    if (!answers) throw new Error("refused");
    return true;
  };
  return {
    c,
    changes,
    probe,
    probes: () => probes,
    now: () => now,
    server: (up: boolean) => void (answers = up),
    /** Lets the clock run with a tick every second, and a sample every 2 s while `samples`. */
    async run(ms: number, samples = false) {
      for (let passed = TICK_MS; passed <= ms; passed += TICK_MS) {
        now += TICK_MS;
        if (samples && passed % 2000 === 0) c.heard();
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

test("asking by hand answers at once, and a sample that arrives meanwhile wins", async () => {
  const s = setup();
  s.server(false);
  await s.run(STALE_MS);
  await s.c.ask(s.probe);
  assert.equal(s.c.get().state, "lost");
  let answer = (_: boolean) => {};
  const slow = s.c.ask(() => new Promise<boolean>((done) => (answer = done)));
  s.c.heard();
  answer(false);
  await slow;
  assert.equal(s.c.get().state, "live");
});
