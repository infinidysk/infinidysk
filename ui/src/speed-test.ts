// Speed test job rules: which job a dialog shows, what closing it stops, and what a start may claim before it runs.
// Pure, so Node runs them as they are: `npm test`.
import type { Schemas } from "./api/client";

export type Job = Schemas["Job"];
export type Run = Schemas["Run"];
export type RunState = Schemas["RunState"];
export type Preview = Schemas["SpeedTestPreview"];
export type Speed = Schemas["Speed"];

/** The job still holds connections or may start to. */
export function active(state: RunState | undefined): boolean {
  return state === "pending" || state === "running" || state === "stopping";
}

/**
 * What a dialog follows. `draft` before Start, `starting` while the start request is out, then the one job the
 * server returned (or the one the dialog reopened). `since` is when the dialog learned the ID: a status read
 * before then may still show the previous job.
 */
export type Track = { kind: "draft" } | { kind: "starting" } | { kind: "job"; id: string; since: number };

/** The tracked job as the last status read shows it. */
export type View = { kind: "waiting" } | { kind: "job"; job: Job } | { kind: "gone" };

/**
 * Only the tracked ID counts. Another job, or none, is `waiting` until a status read from after `since` arrives;
 * then the tracked job is `gone` (a restart or a newer job replaced it), and never someone else's job.
 */
export function viewOf(status: { job?: Job | null } | undefined, updatedAt: number, id: string, since: number): View {
  const job = status?.job;
  if (job?.id === id) return { kind: "job", job };
  return status !== undefined && updatedAt > since ? { kind: "gone" } : { kind: "waiting" };
}

/** Keep reading the status while the tracked job may still change. */
export function watching(track: Track, view: View | null): boolean {
  if (track.kind !== "job" || view === null) return false;
  return view.kind === "waiting" || (view.kind === "job" && active(view.job.state));
}

/**
 * The job ID closing the dialog stops, or `null`. Only the tracked job, only while it may still be running: an ended
 * job needs nothing, a stopping one is already told, and a gone one is not ours to touch. A start still in flight
 * returns `null` here; its answer stops the job it created (`afterStart`).
 */
export function stopOnClose(track: Track, view: View | null): string | null {
  if (track.kind !== "job") return null;
  if (view?.kind === "gone") return null;
  if (view?.kind === "job" && (view.job.state === "stopping" || !active(view.job.state))) return null;
  return track.id;
}

/** What to do with the ID a start returned: follow it, or stop it because the dialog closed meanwhile. */
export function afterStart(closed: boolean, id: string, now: number): { follow: Track } | { stop: string } {
  return closed ? { stop: id } : { follow: { kind: "job", id, since: now } };
}

/**
 * The estimate to show, or `null` for unknown. The server holds its estimate to the download limit, so a run that
 * ignores the limit has no estimate.
 */
export function shownEstimate(preview: Preview, ignoreLimit: boolean): number | null {
  if (ignoreLimit && preview.limit_mb_per_s != null) return null;
  return preview.estimate_bytes ?? null;
}

/** The progress of the timed part in percent, or `undefined` before it starts. */
export function timedPercent(sample: Schemas["Sample"] | null | undefined): number | undefined {
  if (!sample) return undefined;
  const total = sample.warmup_ms + sample.window_ms;
  if (total <= 0) return undefined;
  return Math.min(100, Math.round((sample.elapsed_ms / total) * 100));
}

/**
 * Connections a stored speed covers when that is fewer than were configured then, or the configured limit changed
 * since: `null` when nothing is worth saying, and always for an older record without counts.
 */
export function speedConnections(speed: Speed, configured: number): { sustained: number; of: number } | null {
  const sustained = speed.sustained_connections;
  const of = speed.configured_connections;
  if (sustained == null || of == null) return null;
  return sustained < of || of !== configured ? { sustained, of } : null;
}

/** The depth a stored speed ran at when it differs from the saved one; `null` for an older record without it. */
export function speedDepth(speed: Speed, saved: number): number | null {
  return speed.depth != null && speed.depth !== saved ? speed.depth : null;
}
