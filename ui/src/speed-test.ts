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
 * The estimated download to show, or `null` for unknown. The server holds its estimate to the download limit, so a run
 * that ignores the limit has no estimate. It is what the test likely downloads, not what it reserves.
 */
export function shownEstimate(preview: Preview, ignoreLimit: boolean): number | null {
  if (ignoreLimit && preview.limit_mb_per_s != null) return null;
  return preview.estimate_bytes ?? null;
}

/**
 * The budget to submit: the typed one, held to the remaining quota the dialog shows, so a quota that grew since then
 * never raises it. The server holds it to the remaining quota at the start as well.
 */
export function submittedBudget(typed: number, remaining: number | null | undefined): number {
  return remaining != null && remaining > 0 ? Math.min(typed, remaining) : typed;
}

const MB = 1_000_000;
const DEFAULT_SUGGESTED_BYTES = 2_000_000_000;
const TIMED_SECONDS = 13;

function roundUpMb(bytes: number): number {
  const mb = Math.ceil(bytes / MB);
  if (mb <= 100) return Math.max(10, Math.ceil(mb / 10) * 10);
  if (mb <= 1000) return Math.ceil(mb / 100) * 100;
  return Math.ceil(mb / 500) * 500;
}

/**
 * An example budget in decimal MB that leaves room above the in-flight reserve and any known estimate or download
 * limit, held to the remaining quota since the start holds the budget to it anyway: whole MB, or the exact quota
 * when whole MB would not clear the reserve. Only an input placeholder; the user still enters a budget explicitly.
 */
export function suggestedBudgetMb(preview: Preview, ignoreLimit: boolean): number {
  const remaining = preview.remaining_quota_bytes;
  const suggested = unheldBudgetMb(preview, ignoreLimit);
  if (remaining == null || remaining <= 0) return suggested;
  const wholeMb = Math.floor(remaining / MB);
  // Below 1 MB, or when whole MB would fall to the in-flight reserve, suggest the exact remaining quota; the budget
  // input takes six decimals.
  if (wholeMb * MB <= preview.in_flight_bytes) return Math.floor(remaining) / MB;
  return Math.min(suggested, wholeMb);
}

function unheldBudgetMb(preview: Preview, ignoreLimit: boolean): number {
  const floor = preview.in_flight_bytes;
  const estimate = shownEstimate(preview, ignoreLimit);
  if (estimate != null) {
    return roundUpMb(Math.max(estimate * 1.25, floor * 1.25));
  }
  if (!ignoreLimit && preview.limit_mb_per_s != null) {
    return roundUpMb(preview.limit_mb_per_s * MB * TIMED_SECONDS + floor);
  }
  return roundUpMb(Math.max(DEFAULT_SUGGESTED_BYTES, floor * 2));
}

/** The progress of the timed part in percent, or `undefined` before it starts. */
export function timedPercent(sample: Schemas["Sample"] | null | undefined): number | undefined {
  if (!sample) return undefined;
  const total = sample.warmup_ms + sample.window_ms;
  if (total <= 0) return undefined;
  return Math.min(100, Math.round((sample.elapsed_ms / total) * 100));
}

/**
 * The rate a run may show. A live rate only while the warm-up or the measured window runs, and a result only for a
 * done run. A stopping, stopped or failed run shows none, whatever its last sample carries: after a stop that sample
 * can count replies read after the window. Cleanup shows none until the result is verified.
 */
export type Rate =
  | { kind: "warming" }
  | { kind: "window"; mb_per_s: number | null }
  | { kind: "checking" }
  | { kind: "result"; mb_per_s: number | null }
  | { kind: "none" };

export function shownRate(run: Run): Rate | null {
  const s = run.sample;
  if (!s) return null;
  if (run.state === "done") return { kind: "result", mb_per_s: s.mb_per_s ?? null };
  if (run.state !== "running") return { kind: "none" };
  if (s.warming || run.phase === "warming_up") return { kind: "warming" };
  if (run.phase === "measuring") return { kind: "window", mb_per_s: s.mb_per_s ?? null };
  return { kind: "checking" };
}

/**
 * The connections a stored speed covers, when that is fewer than were configured then, or the configured limit changed
 * since: the ones that delivered data, the ones kept for playback (`null` when not recorded) and the configured limit
 * then. Kept connections are not lost capacity, so both always show together. `null` when nothing is worth saying, and
 * always for an older record without counts.
 */
export function speedConnections(
  speed: Speed,
  configured: number,
): { productive: number; reserved: number | null; configured: number } | null {
  const productive = speed.sustained_connections;
  const of = speed.configured_connections;
  if (productive == null || of == null) return null;
  if (productive >= of && of === configured) return null;
  return { productive, reserved: speed.reserved_connections ?? null, configured: of };
}

/** The depth a stored speed ran at when it differs from the saved one; `null` for an older record without it. */
export function speedDepth(speed: Speed, saved: number): number | null {
  return speed.depth != null && speed.depth !== saved ? speed.depth : null;
}
