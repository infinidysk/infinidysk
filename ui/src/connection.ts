import { useSyncExternalStore } from "react";

/** The server sends a sample every 2 s. After three missed ones, what is on screen is old. */
export const STALE_MS = 6_000;
/** After this long without a sample, and then this often, the page asks the server itself. A restart is usually over by then. */
export const PROBE_MS = 10_000;
/** How often `tick` runs. */
export const TICK_MS = 1_000;

/**
 * - `live`: samples arrive.
 * - `stale`: they stopped a moment ago.
 * - `lost`: the server does not answer either.
 * - `polling`: the server answers, but its samples do not get through, for example because a proxy holds them back.
 */
export type ConnectionState = "live" | "stale" | "lost" | "polling";

export type Connection = {
  state: ConnectionState;
  /** When the values on screen were true, as Unix milliseconds. */
  at: number;
};

/** Tells from the age of the last sample whether live values are still true. `probe` asks the server without the stream. */
export function createConnection(now: () => number = Date.now) {
  let current: Connection = { state: "live", at: now() };
  const listeners = new Set<() => void>();
  let sample = now();
  let lastTick = now();
  // Silence while the page ran. A tab that slept, or a phone that was locked, could not hear anything.
  let quiet = 0;
  let nextProbe = PROBE_MS;
  let probing: Promise<void> | undefined;

  const set = (state: ConnectionState) => {
    // Live values change every 2 s, so only a change of state, or of the time that is shown, redraws the readers.
    if (state === current.state && (state === "live" || sample === current.at)) return;
    current = { state, at: sample };
    listeners.forEach((run) => run());
  };
  const ask = (probe: () => Promise<boolean>) => {
    probing ??= (async () => {
      const since = quiet;
      const answered = await probe().catch(() => false);
      probing = undefined;
      nextProbe = quiet + PROBE_MS;
      // The stream was quicker.
      if (quiet < since || current.state === "live") return;
      if (answered) sample = now();
      set(answered ? "polling" : "lost");
    })();
    return probing;
  };
  return {
    get: () => current,
    subscribe(run: () => void) {
      listeners.add(run);
      return () => void listeners.delete(run);
    },
    /** A sample arrived. */
    heard() {
      sample = now();
      quiet = 0;
      nextProbe = PROBE_MS;
      set("live");
    },
    /** Once per `TICK_MS`. */
    tick(probe: () => Promise<boolean>) {
      const at = now();
      quiet += Math.min(at - lastTick, 2 * TICK_MS);
      lastTick = at;
      if (current.state === "live" && at - sample >= STALE_MS) set("stale");
      if (quiet >= nextProbe) void ask(probe);
    },
    /** Asks right away, for a person who does not want to wait. */
    ask,
  };
}

/** The one connection of this tab. The app shell feeds it (`useLiveUpdates`). */
export const connection = createConnection();

export const useConnection = () => useSyncExternalStore(connection.subscribe, connection.get);

let restarts = 0;
const restartListeners = new Set<() => void>();
const countRestarts = (by: number) => {
  restarts += by;
  restartListeners.forEach((run) => run());
};

/** Marks a restart that this tab started until the returned function runs. Its own dialog shows the progress. */
export function expectRestart() {
  countRestarts(1);
  let over = false;
  return () => {
    if (!over) countRestarts(-1);
    over = true;
  };
}

/** Whether this tab waits for a restart it started, so silence is no surprise. */
export const useExpectedRestart = () =>
  useSyncExternalStore(
    (run) => {
      restartListeners.add(run);
      return () => void restartListeners.delete(run);
    },
    () => restarts > 0,
  );
