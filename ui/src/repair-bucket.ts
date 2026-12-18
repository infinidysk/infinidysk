// Repair bucket access and refresh rules. Pure, so Node runs them as they are: `npm test`.
import type { Schemas } from "./api/client";

export type BucketStatus = Schemas["BucketStatus"];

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

/**
 * Why the bound bucket cannot be read, as the server names it. The generated schema types this
 * field as another `Problem`, so it is read as unknown and only a string counts.
 */
export function problem(status: BucketStatus): string | undefined {
  const connection = status.connection;
  if (connection.state !== "unavailable") return undefined;
  const code: unknown = connection.problem;
  return typeof code === "string" ? code : undefined;
}

/** Connecting settles in seconds; an unavailable bucket retries with backoff on the server. */
export const CONNECTING_POLL_MS = 2000;
export const UNAVAILABLE_POLL_MS = 10_000;
/** Transfer counters move only while uploads run and wait. */
export const UPLOADS_POLL_MS = 5000;
/** The PAR2 overview reads the catalog, so it refreshes more slowly for uploads alone. */
export const JOBS_UPLOADS_POLL_MS = 10_000;

/** Whether queued uploads are moving now: uploads run and some wait. */
export const uploading = (status: BucketStatus | undefined, pendingUploads: number) =>
  !!status && pendingUploads > 0 && access(status) === "uploading";

/**
 * How often to reread the bucket status. Nothing polls while the experiment, access or uploads
 * are off, or while the state only changes with a settings save or a pause or resume; those
 * refresh the status themselves.
 */
export function bucketPoll(status: BucketStatus | undefined, pendingUploads: number): number | false {
  if (!status) return false;
  const a = access(status);
  if (a === "connecting") return CONNECTING_POLL_MS;
  if (a === "unavailable") return UNAVAILABLE_POLL_MS;
  return uploading(status, pendingUploads) ? UPLOADS_POLL_MS : false;
}
