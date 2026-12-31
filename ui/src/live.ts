import type { InvalidateQueryFilters, Query, QueryClient } from "@tanstack/react-query";

/** Least time between the end of one refresh of a list and the start of the next. */
export const REFRESH_GAP_MS = 2000;

export type Timer = {
  now: () => number;
  setTimeout: (run: () => void, ms: number) => number;
  clearTimeout: (id: number | undefined) => void;
};

const browserTimer: Timer = {
  now: () => performance.now(),
  setTimeout: (run, ms) => window.setTimeout(run, ms),
  clearTimeout: (id) => window.clearTimeout(id),
};

type Target = "queue" | "history" | "health" | "summary" | "needs" | "par2" | "file" | "torrents" | "debrid" | "other";

const lists = new Set(["queue", "history", "health", "par2", "par2-jobs", "file", "torrents", "debrid"]);

const targets: Record<Target, InvalidateQueryFilters> = {
  queue: { queryKey: ["queue"] },
  history: { queryKey: ["history"] },
  // The summary is its own target: it is the slow query, and both history and health changes move it.
  health: { queryKey: ["health"], predicate: (query) => !["summary", "action-needed"].includes(String(query.queryKey[1])) },
  summary: { queryKey: ["health", "summary"], exact: true },
  // The Needs action list is its own target for the same reason: a deleted file leaves it, and a delete reports a
  // history change only.
  needs: { queryKey: ["health", "action-needed"] },
  // PAR2 checks and repairs change file health, so they follow health events.
  par2: { predicate: (query) => ["par2", "par2-jobs"].includes(String(query.queryKey[0])) },
  // A published repair changes one file's segments and health. File lists can be large,
  // so they still refresh only on resync.
  file: { queryKey: ["file"] },
  torrents: { queryKey: ["torrents"] },
  // The state of an account and what is known about its files.
  debrid: { queryKey: ["debrid"] },
  // Everything else, refreshed only on resync.
  other: { predicate: (query) => !lists.has(String(query.queryKey[0])) },
};

const marks: Record<string, Target[]> = {
  queue: ["queue"],
  // Deleting a file reports a history change only.
  history: ["history", "summary", "needs"],
  health: ["health", "summary", "needs", "par2", "file"],
  // An account that stops or serves again reports a change of its jobs, and so does a file that gets lost.
  torrents: ["torrents", "debrid", "file"],
  resync: ["queue", "history", "health", "summary", "needs", "par2", "file", "torrents", "debrid", "other"],
  // Only list changes are sent as events, so only lists can have been missed.
  reconnect: ["queue", "history", "health", "summary", "needs", "par2", "file", "torrents", "debrid"],
};

/** Refreshes one target at most once per gap, and once more for changes that arrive while it runs. */
function limiter(client: QueryClient, filters: InvalidateQueryFilters, timer: Timer, gap: number) {
  let pending = false;
  let running = false;
  let disposed = false;
  let scheduled: number | undefined;
  let lastEnd = -Infinity;
  const schedule = () => {
    if (disposed || running || !pending || scheduled !== undefined) return;
    scheduled = timer.setTimeout(() => void run(), Math.max(0, lastEnd + gap - timer.now()));
  };
  const run = async () => {
    scheduled = undefined;
    pending = false;
    running = true;
    // A fetch already in flight may have started before the change, and the invalidation joins it.
    const joined = client
      .getQueryCache()
      .findAll(filters)
      .filter((query) => query.state.fetchStatus === "fetching");
    try {
      // This swallows fetch errors; the next change refreshes again.
      await client.invalidateQueries(filters, { cancelRefetch: false });
    } finally {
      running = false;
      lastEnd = timer.now();
      if (joined.some((query) => query.state.status !== "error")) pending = true;
      schedule();
    }
  };
  return {
    mark() {
      pending = true;
      schedule();
    },
    dispose() {
      disposed = true;
      timer.clearTimeout(scheduled);
      scheduled = undefined;
    },
  };
}

/** Turns server change events into bounded query refreshes for one tab. */
export function liveRefresh(client: QueryClient, timer: Timer = browserTimer, gap = REFRESH_GAP_MS) {
  const limiters = Object.fromEntries(
    Object.entries(targets).map(([name, filters]) => [name, limiter(client, filters, timer, gap)]),
  ) as Record<Target, ReturnType<typeof limiter>>;
  const mark = (event: string) => marks[event]?.forEach((target) => limiters[target].mark());
  let opened = false;
  return {
    /** Handles a `queue`, `history`, `health`, `torrents` or `resync` event. */
    change: mark,
    /** Handles the stream opening; changes made while it was down were never sent. */
    opened() {
      if (opened) mark("reconnect");
      opened = true;
    },
    dispose() {
      Object.values(limiters).forEach((l) => l.dispose());
    },
  };
}

/**
 * Loads again what failed while the server was away, now and not at its next poll. A read that is still on its way may
 * yet bring the failure of the outage. Then it gets one more try.
 */
export function reloadFailed(client: QueryClient) {
  const again = ({ queryKey }: Query) => void client.refetchQueries({ queryKey, exact: true, type: "active" });
  for (const query of client.getQueryCache().findAll({ type: "active" })) {
    if (query.state.fetchStatus === "fetching") query.promise?.catch(() => again(query));
    else if (query.state.status === "error") again(query);
  }
}
