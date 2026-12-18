// Repair bucket access and refresh rules. Pure, so Node runs them as they are: `npm test`.
import type { Schemas } from "./api/client";

export type BucketStatus = Schemas["BucketStatus"];
export type Detach = Schemas["RepairBucketDetach"];

/** One cache entry for the bucket's live access, shared by Health, Stats and the bucket settings. */
export const bucketKey = ["par2", "bucket"] as const;

/** What the server's connection state means for someone reading Health or Stats. */
export type Access =
  | "experiment_off"
  | "off"
  | "unbound"
  | "reconnect"
  | "connecting"
  | "uploading"
  | "paused"
  | "needs_write_test"
  | "unavailable"
  | "mismatch";

export function access(status: BucketStatus): Access {
  const connection = status.connection;
  switch (connection.state) {
    case "disabled":
      return "experiment_off";
    case "ready":
      // The saved mode can say active while this connection has no tested write mode.
      if (connection.uploads) return "uploading";
      return status.needs_write_test ? "needs_write_test" : "paused";
    default:
      return connection.state;
  }
}

const UNREADABLE: readonly string[] = ["experiment_off", "off", "unbound", "reconnect", "unavailable", "mismatch"];

/**
 * Whether reads of repairs kept only in a bucket fail now. Connecting, or a state this UI does
 * not know, is not known to fail.
 */
export const unreadable = (a: Access) => UNREADABLE.includes(a);

/** A read failure can coexist with a ready connection and working upload controls. */
export function problem(status: BucketStatus): Schemas["BucketProblem"] | undefined {
  const connection = status.connection;
  return connection.state === "unavailable" ? connection.problem : status.read_problem ?? undefined;
}

/**
 * Whether a destination is bound: references wait for it, and a detach can clear it. A state this UI does not know
 * counts as bound; the server refuses a detach without one.
 */
export function bound(status: BucketStatus): boolean {
  const connection = status.connection;
  if (connection.state === "off") return connection.bound;
  return connection.state !== "disabled" && connection.state !== "unbound";
}

/**
 * Which detach Settings shows: one running, one that stopped while the bucket is still bound and not uploading, or one
 * that cleared the binding. The server keeps the last detach until a restart, so a result the bucket moved past since
 * is hidden.
 */
export function detachShown(status: BucketStatus | undefined): Detach["state"] | null {
  const detach = status?.detach;
  if (!detach) return null;
  switch (detach.state) {
    case "restoring":
      return "restoring";
    case "failed":
      return bound(status) && access(status) !== "uploading" ? "failed" : null;
    case "detached":
      return bound(status) ? null : "detached";
    default:
      return null;
  }
}

/**
 * Local repair storage after a detach brings `localBytes` back. `total` is null when the current use is unknown;
 * `over` is then null too, unless the repairs alone pass the normal size.
 */
export function detachSpace(localBytes: number, usedBytes: number | null | undefined, quotaBytes: number) {
  const total = usedBytes == null ? null : usedBytes + localBytes;
  const over = total == null ? (localBytes > quotaBytes ? true : null) : total > quotaBytes;
  return { total, over };
}

/** A detach moves its counters every few seconds; it runs in the background on the server. */
export const DETACH_POLL_MS = 2000;

/** Connecting settles in seconds; an unavailable bucket retries with backoff on the server. */
export const CONNECTING_POLL_MS = 2000;
export const UNAVAILABLE_POLL_MS = 10_000;
/** Reads and backups move the counters even while uploads are paused. */
export const READS_POLL_MS = 30_000;
export const UPLOADS_POLL_MS = 5000;
/** The PAR2 overview reads the catalog, so it refreshes more slowly for uploads alone. */
export const JOBS_UPLOADS_POLL_MS = 10_000;

/** Whether queued uploads are moving now: uploads run and some wait. */
export const uploading = (status: BucketStatus | undefined, pendingUploads: number) =>
  !!status && pendingUploads > 0 && access(status) === "uploading";

/** Refresh counters for every readable connection, more often during uploads. */
export function bucketPoll(status: BucketStatus | undefined, pendingUploads: number): number | false {
  if (!status) return false;
  if (status.detach?.state === "restoring") return DETACH_POLL_MS;
  const a = access(status);
  if (a === "connecting") return CONNECTING_POLL_MS;
  if (a === "unavailable" || status.read_problem) return UNAVAILABLE_POLL_MS;
  if (uploading(status, pendingUploads)) return UPLOADS_POLL_MS;
  return status.connection.state === "ready" ? READS_POLL_MS : false;
}
