import { TriangleAlert } from "lucide-react";
import type { ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { useOutdated } from "./connection";
import { longDuration, pct } from "./format";
import { cn } from "@/lib/utils";

/** Work that has not moved for this long is worth a look, and an estimate made before that is not true any more. */
export const IDLE_MS = 60_000;

/**
 * The one progress bar. Without `percent` the amount of work is unknown: the whole track is tinted, so no edge reads as
 * an amount, and a segment travels along it unless the user prefers reduced motion. It says that work goes on, so it is
 * for work that runs, and it stops while the server is away or the last read of the job failed (`old`).
 */
export function ProgressBar({ label, percent, idle, old }: { label: string; percent?: number; idle?: boolean; old?: boolean }) {
  const outdated = useOutdated() || old;
  return (
    <div
      data-slot="progress"
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={percent === undefined ? undefined : Math.round(percent)}
      className="bg-muted h-1.5 w-full overflow-hidden rounded-full"
    >
      {percent === undefined ? (
        <div data-slot="progress-unknown" className="bg-primary/30 h-full">
          {!outdated && <div data-slot="progress-segment" className="bg-primary h-full w-1/4 motion-safe:animate-(--animate-travel) motion-reduce:hidden" />}
        </div>
      ) : (
        <div
          data-slot="progress-fill"
          className={cn("h-full transition-[width] duration-500", idle ? "bg-warning" : "bg-primary")}
          style={{ width: `${percent}%` }}
        />
      )}
    </div>
  );
}

/**
 * Work that runs now: what it is doing, how far it is and how long it takes, above the bar. The one layout for every job
 * (DESIGN.md › Long-running jobs). The numbers change every few seconds, so a screen reader never announces them, also
 * inside a live region.
 */
export function JobProgress({
  label,
  step,
  percent,
  digits,
  aside,
  idleMs = 0,
  waiting,
  old,
  className,
  children,
}: {
  /** The accessible name of the bar, which names the job. */
  label: string;
  /** What it is doing. Put `role="status"` on it where a change of step is worth an announcement. */
  step: ReactNode;
  /** Undefined while the amount of work is unknown. */
  percent?: number;
  /** Decimals of the percentage, for work that takes hours. */
  digits?: number;
  /** Time left when the server can tell, else the time it has run. */
  aside?: ReactNode;
  /** How long nothing has moved. */
  idleMs?: number;
  /** It stands still because it waits for its turn, so nothing is wrong. */
  waiting?: boolean;
  /** The last read of the job failed, so nobody knows whether it goes on. */
  old?: boolean;
  className?: string;
  /** The counted amounts, in one muted line. */
  children?: ReactNode;
}) {
  const { t } = useTranslation();
  const still = idleMs >= IDLE_MS;
  const idle = still && !waiting;
  const detail = idle ? (
    <span className="text-warning-text">
      <TriangleAlert className="mr-1 inline size-3.5 align-[-0.2em]" aria-hidden />
      {t("progress.idle", { time: longDuration(idleMs) })}
    </span>
  ) : still ? (
    t("progress.waiting")
  ) : (
    aside
  );
  return (
    <div className={cn("space-y-1.5 text-xs", className)}>
      {/* On a narrow row the numbers go under the step, so neither is cut off. */}
      <div className="flex flex-wrap items-baseline justify-between gap-x-3 gap-y-0.5">
        <div className="min-w-0 wrap-anywhere">{step}</div>
        <div aria-live="off" className="text-muted-foreground tabular-nums">
          {percent !== undefined && <span className="text-foreground font-medium">{pct(percent, digits)}</span>}
          {percent !== undefined && detail && " · "}
          {detail}
        </div>
      </div>
      <ProgressBar label={label} percent={percent} idle={idle} old={old} />
      {children && (
        <div aria-live="off" className="text-muted-foreground flex flex-wrap gap-x-3 gap-y-1 tabular-nums">
          {children}
        </div>
      )}
    </div>
  );
}

type MeterPart = { id: string; percent: number; className?: string; color?: string; title?: string };

/**
 * How much of something is used, or a share of a whole. Not progress: it can fall. With `label` it is a meter that a
 * screen reader reads. Without one the same numbers stand beside it as text, and it is skipped.
 */
export function Meter({
  label,
  value = 0,
  parts = [{ id: "value", percent: value }],
  className,
}: {
  label?: string;
  /** Percent, for one part in the accent color. */
  value?: number;
  parts?: MeterPart[];
  className?: string;
}) {
  const total = Math.min(100, parts.reduce((sum, part) => sum + part.percent, 0));
  return (
    <div
      data-slot="meter"
      {...(label === undefined
        ? { "aria-hidden": true }
        : { role: "meter", "aria-label": label, "aria-valuemin": 0, "aria-valuemax": 100, "aria-valuenow": Math.round(total) })}
      className={cn("bg-muted flex h-1.5 overflow-hidden rounded-full", className)}
    >
      {parts.map((part) => (
        <div
          key={part.id}
          title={part.title}
          data-slot="meter-part"
          className={cn("h-full", part.color === undefined && (part.className ?? "bg-primary"))}
          style={{ width: `${part.percent}%`, background: part.color }}
        />
      ))}
    </div>
  );
}
