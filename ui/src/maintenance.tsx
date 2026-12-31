import { Fragment, type ReactNode, useState } from "react";
import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowRight, CircleAlert, Loader2, ScrollText, TriangleAlert } from "lucide-react";
import type { TFunction } from "i18next";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { api, body, type Schemas } from "./api/client";
import { recoveryEstimate, recoverySummary } from "./recovery";
import { ago, bytes, duration, num, pct, seconds, stamp, wallClock } from "./format";
import type { MessageKey } from "./i18n";
import type { Settings as Doc } from "./settings";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Switch } from "@/components/ui/switch";
import {
  ConfirmButton,
  ConfirmDialog,
  Failure,
  Field,
  HowItWorks,
  InfoTip,
  Locked,
  NumberInput,
  PAGE,
  Pager,
  Panel,
  SettingGroup,
  Status,
  TextConfirmDialog,
  TextList,
  type Tone,
} from "./ui";

type Job = Schemas["MaintenanceJob"];
type View = Schemas["MaintenanceView"];
type Report = Schemas["MaintenanceReport"];
type Outcome = Schemas["RunOutcome"];

// The tables below hold message IDs. The component that shows one calls `t()` on it.

export const jobTitles: Record<Job, MessageKey> = {
  "backup-database": "maintenance.jobs.backup_database.title",
  "remove-unlinked": "maintenance.jobs.remove_unlinked.title",
  "remove-unused-torrent-files": "maintenance.jobs.remove_unused_torrent_files.title",
  "remove-unread-downloads": "maintenance.jobs.remove_unread_downloads.title",
  "remove-dead-links": "maintenance.jobs.remove_dead_links.title",
  "compact-database": "maintenance.jobs.compact_database.title",
  "fetch-recovery-data": "maintenance.jobs.fetch_recovery_data.title",
};

/** One sentence on why the job exists, for its InfoTip. The rules are in `jobRules`, under How it works. */
const jobTips: Record<Job, MessageKey> = {
  "backup-database": "maintenance.jobs.backup_database.why",
  "remove-unlinked": "maintenance.jobs.remove_unlinked.why",
  "remove-unused-torrent-files": "maintenance.jobs.remove_unused_torrent_files.why",
  "remove-unread-downloads": "maintenance.jobs.remove_unread_downloads.why",
  "remove-dead-links": "maintenance.jobs.remove_dead_links.why",
  "compact-database": "maintenance.jobs.compact_database.why",
  "fetch-recovery-data": "maintenance.jobs.fetch_recovery_data.why",
};

/** The rules of each job, one list item each, in the How it works section of its card. Keyed `job/rule`, in order. */
const jobRules = {
  "backup-database/what": "maintenance.jobs.backup_database.rules.what",
  "backup-database/checksum": "maintenance.jobs.backup_database.rules.checksum",
  "backup-database/prune": "maintenance.jobs.backup_database.rules.prune",
  "backup-database/room": "maintenance.jobs.backup_database.rules.room",
  "backup-database/order": "maintenance.jobs.backup_database.rules.order",
  "backup-database/postgres": "maintenance.jobs.backup_database.rules.postgres",
  "remove-unlinked/meaning": "maintenance.jobs.remove_unlinked.rules.meaning",
  "remove-unlinked/two_runs": "maintenance.jobs.remove_unlinked.rules.two_runs",
  "remove-unlinked/dry_run": "maintenance.jobs.remove_unlinked.rules.dry_run",
  "remove-unlinked/stops": "maintenance.jobs.remove_unlinked.rules.stops",
  "remove-unlinked/review": "maintenance.jobs.remove_unlinked.rules.review",
  "remove-unlinked/folder_removed": "maintenance.jobs.remove_unlinked.rules.folder_removed",
  "remove-unused-torrent-files/meaning": "maintenance.jobs.remove_unused_torrent_files.rules.meaning",
  "remove-unused-torrent-files/two_runs": "maintenance.jobs.remove_unused_torrent_files.rules.two_runs",
  "remove-unused-torrent-files/library": "maintenance.jobs.remove_unused_torrent_files.rules.library",
  "remove-unused-torrent-files/review": "maintenance.jobs.remove_unused_torrent_files.rules.review",
  "remove-unused-torrent-files/unowned": "maintenance.jobs.remove_unused_torrent_files.rules.unowned",
  "remove-unused-torrent-files/imports": "maintenance.jobs.remove_unused_torrent_files.rules.imports",
  "remove-unread-downloads/scope": "maintenance.jobs.remove_unread_downloads.rules.scope",
  "remove-unread-downloads/played": "maintenance.jobs.remove_unread_downloads.rules.played",
  "remove-unread-downloads/play_counts": "maintenance.jobs.remove_unread_downloads.rules.play_counts",
  "remove-unread-downloads/arr_folders": "maintenance.jobs.remove_unread_downloads.rules.arr_folders",
  "remove-unread-downloads/stays": "maintenance.jobs.remove_unread_downloads.rules.stays",
  "remove-unread-downloads/links_as_of": "maintenance.jobs.remove_unread_downloads.rules.links_as_of",
  "remove-unread-downloads/cap": "maintenance.jobs.remove_unread_downloads.rules.cap",
  "remove-unread-downloads/recording": "maintenance.jobs.remove_unread_downloads.rules.recording",
  "remove-unread-downloads/crash": "maintenance.jobs.remove_unread_downloads.rules.crash",
  "remove-unread-downloads/finish_time": "maintenance.jobs.remove_unread_downloads.rules.finish_time",
  "remove-dead-links/meaning": "maintenance.jobs.remove_dead_links.rules.meaning",
  "remove-dead-links/search": "maintenance.jobs.remove_dead_links.rules.search",
  "remove-dead-links/limit": "maintenance.jobs.remove_dead_links.rules.limit",
  "remove-dead-links/stops": "maintenance.jobs.remove_dead_links.rules.stops",
  "remove-dead-links/review": "maintenance.jobs.remove_dead_links.rules.review",
  "compact-database/threshold": "maintenance.jobs.compact_database.rules.threshold",
  "compact-database/scope": "maintenance.jobs.compact_database.rules.scope",
  "compact-database/waits": "maintenance.jobs.compact_database.rules.waits",
  "compact-database/postgres": "maintenance.jobs.compact_database.rules.postgres",
  "fetch-recovery-data/experiment": "maintenance.jobs.fetch_recovery_data.rules.experiment",
  "fetch-recovery-data/keeps": "maintenance.jobs.fetch_recovery_data.rules.keeps",
  "fetch-recovery-data/order": "maintenance.jobs.fetch_recovery_data.rules.order",
  "fetch-recovery-data/skips": "maintenance.jobs.fetch_recovery_data.rules.skips",
  "fetch-recovery-data/budget": "maintenance.jobs.fetch_recovery_data.rules.budget",
  "fetch-recovery-data/limits": "maintenance.jobs.fetch_recovery_data.rules.limits",
  "fetch-recovery-data/dry_run": "maintenance.jobs.fetch_recovery_data.rules.dry_run",
} as const satisfies Record<`${Job}/${string}`, MessageKey>;

/** The name of each job's How it works button: one whole message per job that starts with the visible text. */
const jobHow: Record<Job, MessageKey> = {
  "backup-database": "maintenance.jobs.backup_database.how",
  "remove-unlinked": "maintenance.jobs.remove_unlinked.how",
  "remove-unused-torrent-files": "maintenance.jobs.remove_unused_torrent_files.how",
  "remove-unread-downloads": "maintenance.jobs.remove_unread_downloads.how",
  "remove-dead-links": "maintenance.jobs.remove_dead_links.how",
  "compact-database": "maintenance.jobs.compact_database.how",
  "fetch-recovery-data": "maintenance.jobs.fetch_recovery_data.how",
};

const jobBlurbs: Record<Job, MessageKey> = {
  "backup-database": "maintenance.jobs.backup_database.blurb",
  "remove-unlinked": "maintenance.jobs.remove_unlinked.blurb",
  "remove-unused-torrent-files": "maintenance.jobs.remove_unused_torrent_files.blurb",
  "remove-unread-downloads": "maintenance.jobs.remove_unread_downloads.blurb_days",
  "remove-dead-links": "maintenance.jobs.remove_dead_links.blurb",
  "compact-database": "maintenance.jobs.compact_database.blurb",
  "fetch-recovery-data": "maintenance.jobs.fetch_recovery_data.blurb",
};

const jobConfirms: Record<Job, MessageKey> = {
  "backup-database": "maintenance.jobs.backup_database.confirm",
  "remove-unlinked": "maintenance.jobs.remove_unlinked.confirm",
  "remove-unused-torrent-files": "maintenance.jobs.remove_unused_torrent_files.confirm",
  "remove-unread-downloads": "maintenance.jobs.remove_unread_downloads.confirm_period",
  "remove-dead-links": "maintenance.jobs.remove_dead_links.confirm",
  "compact-database": "maintenance.jobs.compact_database.confirm",
  "fetch-recovery-data": "maintenance.jobs.fetch_recovery_data.confirm",
};

const jobAbout: Record<Job, MessageKey> = {
  "backup-database": "maintenance.jobs.backup_database.about",
  "remove-unlinked": "maintenance.jobs.remove_unlinked.about",
  "remove-unused-torrent-files": "maintenance.jobs.remove_unused_torrent_files.about",
  "remove-unread-downloads": "maintenance.jobs.remove_unread_downloads.about",
  "remove-dead-links": "maintenance.jobs.remove_dead_links.about",
  "compact-database": "maintenance.jobs.compact_database.about",
  "fetch-recovery-data": "maintenance.jobs.fetch_recovery_data.about",
};

/** The name of the Run daily switch: one whole message per job that starts with the visible "Run daily" label. */
const jobSchedule: Record<Job, MessageKey> = {
  "backup-database": "maintenance.jobs.backup_database.schedule",
  "remove-unlinked": "maintenance.jobs.remove_unlinked.schedule",
  "remove-unused-torrent-files": "maintenance.jobs.remove_unused_torrent_files.schedule",
  "remove-unread-downloads": "maintenance.jobs.remove_unread_downloads.schedule",
  "remove-dead-links": "maintenance.jobs.remove_dead_links.schedule",
  "compact-database": "maintenance.jobs.compact_database.schedule",
  "fetch-recovery-data": "maintenance.jobs.fetch_recovery_data.schedule",
};

/** The title of the dialog that asks before Run now. The jobs in `typedTitles` ask with a typed word instead. */
const jobRunNow: Record<Exclude<Job, TypedJob>, MessageKey> = {
  "backup-database": "maintenance.jobs.backup_database.run_now",
  "remove-dead-links": "maintenance.jobs.remove_dead_links.run_now",
  "compact-database": "maintenance.jobs.compact_database.run_now",
  "fetch-recovery-data": "maintenance.jobs.fetch_recovery_data.run_now",
};

/** Jobs whose Run now deletes files or downloads for good, so it asks for a typed word (DESIGN.md › Modality). */
type TypedJob = "remove-unlinked" | "remove-unused-torrent-files" | "remove-unread-downloads";
const typedTitles: Record<TypedJob, MessageKey> = {
  "remove-unlinked": "maintenance.delete_unlinked.title",
  "remove-unused-torrent-files": "maintenance.delete_torrents.title",
  "remove-unread-downloads": "maintenance.delete_unread.title",
};
const typedConfirms: Record<TypedJob, MessageKey> = {
  "remove-unlinked": "maintenance.delete_unlinked.confirm",
  "remove-unused-torrent-files": "maintenance.delete_torrents.confirm",
  "remove-unread-downloads": "maintenance.delete_unread.confirm",
};
const typedWords: Record<TypedJob, MessageKey> = {
  "remove-unlinked": "maintenance.delete_unlinked.word",
  "remove-unused-torrent-files": "maintenance.delete_torrents.word",
  "remove-unread-downloads": "maintenance.delete_unread.word",
};
const isTyped = (job: Job): job is TypedJob => Object.hasOwn(typedTitles, job);
/** Jobs that remove a file only after two runs found that nothing uses it. */
const waitsForFiles = (job: Job) => job === "remove-unlinked" || job === "remove-unused-torrent-files";

/** Jobs that delete nothing; their Run now confirmation is not red. */
const deletesNothing = new Set<Job>(["backup-database", "compact-database", "fetch-recovery-data"]);

const outcomeLabels: Record<Outcome, MessageKey> = {
  finished: "maintenance.outcome.finished",
  held: "maintenance.outcome.held",
  stopped: "maintenance.outcome.stopped",
  cancelled: "maintenance.outcome.cancelled",
  interrupted: "maintenance.outcome.interrupted",
};

const outcomeTones: Record<Outcome, Tone> = {
  finished: "success",
  held: "warning",
  stopped: "destructive",
  cancelled: "muted",
  interrupted: "muted",
};

const triggers: Record<Schemas["RunTrigger"], MessageKey> = {
  manual: "maintenance.trigger.manual",
  window: "maintenance.trigger.window",
  review: "maintenance.trigger.review",
};

export function useMaintenance(enabled = true) {
  return useQuery({
    enabled,
    queryKey: ["maintenance"],
    queryFn: () => body(api.GET("/api/v1/maintenance")),
    refetchInterval: (q) => (q.state.data?.running ? 2000 : 30_000),
  });
}

/** Whether the report's files can be removed from the review dialog. */
const reviewable = (r: Report) => r.unlinked > 0 && (r.outcome === "held" || (r.dry_run && r.outcome === "finished"));

/** `done / total` of a running job; backup work counts bytes. */
export function progress(job: Job, live: Schemas["LiveMaintenance"]): string {
  const n = job === "backup-database" ? (v: number) => bytes(v) : num;
  return live.total ? `${n(live.done)} / ${n(live.total)}` : live.done ? n(live.done) : "";
}

/** Marks a server reason inside a translated sentence as English. */
const reasonTag = { reason: <span lang="en" /> };

/** One database of a compact run. A name the UI does not know is shown as the server sends it. */
function compacted(t: TFunction, d: Schemas["DatabaseCompaction"]): ReactNode {
  const reason = d.skipped_reason;
  const size = bytes(d.size_bytes_before - (d.size_bytes_after ?? d.size_bytes_before));
  const time = seconds(d.duration_ms ?? 0);
  if (d.name === "library") {
    return reason ? (
      <Trans i18nKey="maintenance.summary.compact.library_skipped" values={{ reason }} components={reasonTag} />
    ) : (
      t("maintenance.summary.compact.library_reclaimed", { size, time })
    );
  }
  if (d.name === "metrics") {
    return reason ? (
      <Trans i18nKey="maintenance.summary.compact.metrics_skipped" values={{ reason }} components={reasonTag} />
    ) : (
      t("maintenance.summary.compact.metrics_reclaimed", { size, time })
    );
  }
  return reason ? (
    <Trans i18nKey="maintenance.summary.compact.other_skipped" values={{ name: d.name, reason }} components={reasonTag} />
  ) : (
    t("maintenance.summary.compact.other_reclaimed", { name: d.name, size, time })
  );
}

/**
 * The result of a run in whole sentences. Each count has its own sentence where a run reports several; where one
 * sentence holds two numbers, `count` picks the plural form and the other number is a plain placeholder.
 */
function summary(t: TFunction, r: Report): ReactNode {
  if (r.outcome === "stopped") return r.reason ? t("maintenance.summary.stopped_early") : t("maintenance.summary.safety_check_failed");
  if (r.job === "backup-database") {
    const b = r.backup;
    if (!b) return t("maintenance.summary.backup.none");
    const wrote = { name: b.name, size: bytes(b.size_bytes), time: duration(Math.max(1, Math.round(b.duration_ms / 1000))) };
    return b.pruned > 0
      ? t("maintenance.summary.backup.wrote_pruned", { ...wrote, count: b.pruned, pruned_size: bytes(b.pruned_bytes) })
      : t("maintenance.summary.backup.wrote", wrote);
  }
  if (r.job === "compact-database") {
    if (!r.databases.length) return t("maintenance.summary.compact.nothing");
    return r.databases.map((d, i) => (
      <Fragment key={d.name}>
        {i > 0 && " "}
        {compacted(t, d)}
      </Fragment>
    ));
  }
  if (r.job === "fetch-recovery-data") return r.recovery ? recoverySummary(t, r, r.recovery) : t("maintenance.summary.recovery.none");
  const sentences: string[] = [];
  if (r.job === "remove-unread-downloads") {
    if (r.dry_run) {
      sentences.push(
        r.unlinked
          ? t("maintenance.summary.unread.would_remove", { count: r.unlinked, size: bytes(r.unlinked_bytes) })
          : t("maintenance.summary.nothing_to_remove"),
      );
    } else {
      sentences.push(
        r.removed
          ? t("maintenance.summary.unread.removed", { count: r.removed, size: bytes(r.removed_bytes) })
          : t("maintenance.summary.removed_nothing"),
      );
    }
    if (r.skipped_open) sentences.push(t("maintenance.summary.unread.later", { count: r.skipped_open }));
    return sentences.join(" ");
  }
  if (r.job === "remove-dead-links") {
    if (r.outcome === "held") {
      const found = t("maintenance.summary.links.held", { count: r.unlinked, checked: r.checked });
      return (
        <>
          {found} {r.reason ? <span lang="en">{r.reason}</span> : t("maintenance.summary.links.held_reason")}
        </>
      );
    }
    if (r.dry_run) return r.unlinked ? t("maintenance.summary.links.would_remove", { count: r.unlinked }) : t("maintenance.summary.links.none");
    sentences.push(r.removed ? t("maintenance.summary.links.removed", { count: r.removed }) : t("maintenance.summary.removed_nothing"));
    if (r.skipped_open) sentences.push(t("maintenance.summary.links.later", { count: r.skipped_open }));
    return sentences.join(" ");
  }
  if (r.outcome === "held") {
    return r.reason ? (
      <Trans
        i18nKey="maintenance.summary.unlinked.held"
        count={r.unlinked}
        values={{ checked: r.checked, newly: r.newly_unlinked, reason: r.reason }}
        components={reasonTag}
      />
    ) : (
      t("maintenance.summary.unlinked.held_mostly_new", { count: r.unlinked, checked: r.checked, newly: r.newly_unlinked })
    );
  }
  if (r.dry_run) {
    if (!r.unlinked) return t("maintenance.summary.nothing_to_remove");
    sentences.push(t("maintenance.summary.unlinked.would_remove", { count: r.unlinked - r.deferred, total: r.unlinked, size: bytes(r.unlinked_bytes) }));
  } else {
    sentences.push(
      r.removed
        ? t("maintenance.summary.unlinked.removed", { count: r.removed, size: bytes(r.removed_bytes) })
        : t("maintenance.summary.removed_nothing"),
    );
  }
  if (r.deferred) sentences.push(t("maintenance.summary.unlinked.waiting", { count: r.deferred }));
  if (!r.dry_run && r.skipped_open) sentences.push(t("maintenance.summary.unlinked.open", { count: r.skipped_open }));
  if (!r.dry_run && r.folders_removed) sentences.push(t("maintenance.summary.unlinked.folders", { count: r.folders_removed }));
  return sentences.join(" ");
}

/** The maintenance settings page: the window, each job, and recent runs. */
export function MaintenancePanel({
  value,
  locked,
  invalid,
  unreadScopeDirty,
  recoveryBudgetDirty,
  onChange,
}: {
  value: Doc["maintenance"];
  locked: (path: string) => boolean;
  /** The save error of a settings path. */
  invalid: (path: string) => string | undefined;
  /** The draft changes which downloads remove unread downloads may delete. */
  unreadScopeDirty: boolean;
  /** The draft changes how much fetch recovery data may download per run. */
  recoveryBudgetDirty: boolean;
  onChange: (value: Doc["maintenance"]) => void;
}) {
  const { t } = useTranslation();
  const view = useMaintenance();
  const w = view.data?.window;
  const sameDay = w && w.start_local.slice(0, 10) === w.end_local.slice(0, 10);
  return (
    <div className="space-y-8">
      <Field
        id="maintenance-window"
        group
        label={
          <>
            {t("maintenance.window.label")}
            <Locked locked={locked("maintenance.window")} />
          </>
        }
        hint={
          <>
            {view.data ? t("maintenance.window.hint_zone", { zone: view.data.time_zone }) : t("maintenance.window.hint")}
            {w && " "}
            {w &&
              (w.active
                ? t("maintenance.window.open_until", { end: wallClock(w.end_local, !sameDay) })
                : t("maintenance.window.next", { start: wallClock(w.start_local, true), end: wallClock(w.end_local, !sameDay) }))}
          </>
        }
      >
        <div className="flex items-center gap-2">
          <Input
            type="time"
            aria-label={t("maintenance.window.start")}
            className="w-40"
            required
            disabled={locked("maintenance.window")}
            value={value.window.start}
            onChange={(e) => onChange({ ...value, window: { ...value.window, start: e.target.value } })}
          />
          <span className="text-muted-foreground">{t("maintenance.window.to")}</span>
          <Input
            type="time"
            aria-label={t("maintenance.window.end")}
            className="w-40"
            required
            disabled={locked("maintenance.window")}
            value={value.window.end}
            onChange={(e) => onChange({ ...value, window: { ...value.window, end: e.target.value } })}
          />
        </div>
      </Field>

      <div className="space-y-3">
        <h3 className="font-medium">{t("maintenance.jobs_heading")}</h3>
        {(view.data?.jobs ?? []).map((j, i) =>
          j.job === "backup-database" ? (
            <BackupStep
              key={j.job}
              job={j}
              step={i + 1}
              running={view.data?.running ?? null}
              scheduled={j.always_scheduled || value.scheduled.includes(j.job)}
            />
          ) : j.job === "fetch-recovery-data" ? (
            <RecoveryJob
              key={j.job}
              job={j}
              step={i + 1}
              running={view.data?.running ?? null}
              value={value}
              locked={locked}
              invalid={invalid}
              unsaved={recoveryBudgetDirty}
              onChange={onChange}
            />
          ) : (
            <JobCard
              key={j.job}
              job={j}
              step={i + 1}
              running={view.data?.running ?? null}
              scheduled={j.always_scheduled || value.scheduled.includes(j.job)}
              locked={locked("maintenance.scheduled")}
              unsaved={j.job === "remove-unread-downloads" && unreadScopeDirty}
              onScheduled={(on) =>
                onChange({ ...value, scheduled: on ? [...value.scheduled, j.job] : value.scheduled.filter((s) => s !== j.job) })
              }
            >
              {j.job === "remove-unread-downloads" && <UnreadScope value={value} locked={locked} invalid={invalid} onChange={onChange} />}
            </JobCard>
          ),
        )}
        {view.isError && (
          <p lang="en" className="text-destructive">
            {view.error.message}
          </p>
        )}
      </div>

      <Runs runs={view.data?.runs ?? []} />
    </div>
  );
}

/** A step the server reports while a job runs. It is server text, so it stays English. */
function Step({ live }: { live: Schemas["LiveMaintenance"] }) {
  return <span lang="en">{live.step}</span>;
}

/** The backup job's place in the window order; its controls live on Settings → Backups. */
function BackupStep({
  job,
  step,
  running,
  scheduled,
}: {
  job: Schemas["MaintenanceJobView"];
  step: number;
  running: Schemas["LiveMaintenance"] | null;
  scheduled: boolean;
}) {
  const { t } = useTranslation();
  const mine = running?.job === job.job ? running : null;
  const r = job.report;
  return (
    <div className="bg-card flex flex-wrap items-center justify-between gap-x-4 gap-y-2 rounded-lg border p-4">
      <div className="min-w-0">
        <div className="flex items-center gap-1.5 font-medium">
          <StepNumber step={step} />
          {t(jobTitles[job.job])}
        </div>
        <p className="text-muted-foreground mt-0.5 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
          {mine ? (
            <span className="flex items-center gap-1.5">
              <Loader2 className="text-primary size-3.5 animate-spin" />
              <span>
                <Step live={mine} /> {progress(job.job, mine)}
              </span>
            </span>
          ) : (
            <>
              {job.unavailable_reason ? (
                <span lang="en" className="text-warning-text">
                  {job.unavailable_reason}
                </span>
              ) : (
                <span>
                  {job.always_scheduled
                    ? t("maintenance.schedule.always")
                    : scheduled
                      ? t("maintenance.schedule.daily")
                      : t("maintenance.schedule.off")}
                </span>
              )}
              {r && (
                <>
                  <span aria-hidden>·</span>
                  <Status tone={outcomeTones[r.outcome]}>{t(outcomeLabels[r.outcome])}</Status>
                  <span title={stamp(r.finished_ms)}>{ago(r.finished_ms)}</span>
                </>
              )}
            </>
          )}
        </p>
      </div>
      <Button type="button" variant="outline" size="sm" asChild>
        <Link to="/settings/backups">
          {t("maintenance.backups_link")} <ArrowRight />
        </Link>
      </Button>
    </div>
  );
}

/** Which downloads remove unread downloads may delete. */
function UnreadScope({
  value,
  locked,
  invalid,
  onChange,
}: {
  value: Doc["maintenance"];
  locked: (path: string) => boolean;
  invalid: (path: string) => string | undefined;
  onChange: (value: Doc["maintenance"]) => void;
}) {
  const { t } = useTranslation();
  return (
    <div className="space-y-4 border-t px-4 py-3">
      <Field
        id="unread-days"
        layout="row"
        label={
          <>
            {t("maintenance.unread.days")}
            <Locked locked={locked("maintenance.unread_days")} />
          </>
        }
        hint={t("maintenance.unread.days_hint")}
        error={invalid("maintenance.unread_days")}
      >
        <NumberInput
          id="unread-days"
          min={7}
          max={65535}
          disabled={locked("maintenance.unread_days")}
          value={value.unread_days}
          onChange={(unread_days) => onChange({ ...value, unread_days })}
        />
      </Field>
      <Field
        id="unread-categories"
        group
        label={
          <>
            {t("maintenance.unread.categories")}
            <Locked locked={locked("maintenance.unread_categories")} />
          </>
        }
        hint={t("maintenance.unread.categories_hint")}
        error={invalid("maintenance.unread_categories")}
      >
        <TextList
          value={value.unread_categories}
          locked={locked("maintenance.unread_categories")}
          onChange={(unread_categories) => onChange({ ...value, unread_categories })}
          item={(n) => t("maintenance.unread.category", { n })}
          remove={(n) => t("maintenance.unread.remove_category", { n })}
          add={t("maintenance.unread.add_category")}
          // A folder name as it appears under /content, the same in every language. i18next-instrument-ignore-next-line
          placeholder="manual"
          empty={t("maintenance.unread.all_categories")}
        />
      </Field>
    </div>
  );
}

/** What a recovery run would cost and what it cannot promise, for the Run now and Run daily confirmations. */
function RecoveryNote({ report, budgetMb }: { report: Report | null; budgetMb: number }) {
  const { t } = useTranslation();
  const e = report?.recovery;
  // Inside a dialog description paragraph, so each part is a block span rather than a paragraph.
  return (
    <>
      {report && e && (
        <span className="text-foreground mt-2 block">
          {[t("maintenance.recovery.note.estimated", { time: ago(report.at_ms) }), ...recoveryEstimate(t, e)].join(" ")}
        </span>
      )}
      {/* A cleared budget field says nothing yet. */}
      {!Number.isNaN(budgetMb) && (
        <span className="mt-2 block">
          {budgetMb > 0
            ? t("maintenance.recovery.note.budget", { size: bytes(budgetMb * 1_000_000) })
            : t("maintenance.recovery.note.no_budget")}
        </span>
      )}
      <span className="mt-2 block">{t("maintenance.recovery.note.costs")}</span>
    </>
  );
}

/**
 * Fetch recovery data: its per-run download budget, and confirmations that show the latest estimate before a real
 * run or a daily schedule. Run now and Run daily wait for an estimate; only an explicit dry run makes one.
 */
function RecoveryJob({
  job,
  step,
  running,
  value,
  locked,
  invalid,
  unsaved,
  onChange,
}: {
  job: Schemas["MaintenanceJobView"];
  step: number;
  running: Schemas["LiveMaintenance"] | null;
  value: Doc["maintenance"];
  locked: (path: string) => boolean;
  invalid: (path: string) => string | undefined;
  /** The draft changes the download budget, which runs read from saved settings. */
  unsaved: boolean;
  onChange: (value: Doc["maintenance"]) => void;
}) {
  const { t } = useTranslation();
  const [asking, setAsking] = useState(false);
  const estimated = !!job.report?.recovery;
  const budgetLocked = locked("maintenance.recovery_download_mb");
  const schedule = (on: boolean) =>
    onChange({ ...value, scheduled: on ? [...value.scheduled, job.job] : value.scheduled.filter((s) => s !== job.job) });
  const note = <RecoveryNote report={job.report ?? null} budgetMb={value.recovery_download_mb} />;
  return (
    <>
      <JobCard
        job={job}
        step={step}
        running={running}
        scheduled={job.always_scheduled || value.scheduled.includes(job.job)}
        locked={locked("maintenance.scheduled")}
        unsaved={unsaved}
        runWaits={estimated ? undefined : t("maintenance.recovery.dry_run_first")}
        confirmNote={note}
        onScheduled={(on) => (on ? setAsking(true) : schedule(false))}
      >
        <div className="space-y-4 border-t px-4 py-3">
          <Field
            id="recovery-budget"
            layout="row"
            label={
              <>
                {t("maintenance.recovery.budget")}
                <Locked locked={budgetLocked} />
              </>
            }
            hint={t("maintenance.recovery.budget_hint")}
            error={invalid("maintenance.recovery_download_mb")}
          >
            <NumberInput
              id="recovery-budget"
              min={0}
              max={4294967295}
              step={1}
              disabled={budgetLocked}
              value={value.recovery_download_mb}
              onChange={(recovery_download_mb) => onChange({ ...value, recovery_download_mb })}
            />
          </Field>
          {!estimated && !job.unavailable_reason && <p className="text-muted-foreground text-xs">{t("maintenance.recovery.preview_first")}</p>}
        </div>
      </JobCard>
      <ConfirmDialog
        open={asking}
        onOpenChange={setAsking}
        variant="default"
        title={t("maintenance.recovery.schedule.title")}
        message={
          <>
            {t("maintenance.recovery.schedule.message")}
            {note}
          </>
        }
        confirm={t("maintenance.recovery.schedule.confirm")}
        onConfirm={() => schedule(true)}
      />
    </>
  );
}

function StepNumber({ step }: { step: number }) {
  return (
    <span className="bg-muted text-muted-foreground mr-0.5 inline-flex size-5 shrink-0 items-center justify-center rounded text-xs tabular-nums">
      {step}
    </span>
  );
}

export function JobCard({
  job,
  step,
  running,
  scheduled,
  locked,
  unsaved,
  runWaits,
  confirmNote,
  onScheduled,
  children,
}: {
  job: Schemas["MaintenanceJobView"];
  /** Its place in the window's run order. */
  step?: number;
  running: Schemas["LiveMaintenance"] | null;
  scheduled: boolean;
  locked: boolean;
  /** Its commands wait though it could run: they run with saved settings, and the draft changes them. */
  unsaved?: boolean;
  /** Why Run now and turning on Run daily wait, though a dry run can go ahead, such as an estimate it needs first. */
  runWaits?: string;
  /** Added to the Run now confirmation, such as what a backup would download first. */
  confirmNote?: ReactNode;
  onScheduled: (on: boolean) => void;
  /** The job's own settings. */
  children?: ReactNode;
}) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [reviewing, setReviewing] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const mine = running?.job === job.job ? running : null;
  const start = useMutation({
    mutationFn: (dry_run: boolean) =>
      body(api.POST("/api/v1/maintenance/{job}/run", { params: { path: { job: job.job } }, body: { dry_run } })),
    onSuccess: (view) => client.setQueryData<View>(["maintenance"], view),
  });
  const cancel = useMutation({
    mutationFn: () => body(api.POST("/api/v1/maintenance/cancel")),
    onSettled: () => void client.invalidateQueries({ queryKey: ["maintenance"] }),
  });
  const r = job.report;
  const busy = !!running || start.isPending;
  const id = `job-${job.job}`;
  const card = `card-${job.job}`;
  /** Its commands wait for a reason shown on the card: the server's, or unsaved settings. */
  const waits = !!job.unavailable_reason || !!unsaved;
  const runWait = waits || !!runWaits;
  /** Another job runs, so this one's commands wait. */
  const other = !!running && !mine;

  return (
    <SettingGroup id={card} aria-describedby={`${card}-hint`} className="bg-card rounded-lg border">
      {/* Wraps on phones, so a Set by environment badge moves the switch below instead of squeezing the title. */}
      <div className="flex flex-wrap items-start justify-between gap-x-4 gap-y-2 p-4">
        <div className="min-w-0 flex-1 basis-56">
          <div className="flex items-center gap-1.5 font-medium">
            {step != null && <StepNumber step={step} />}
            <span id={`${card}-label`}>{t(jobTitles[job.job])}</span>
            <InfoTip label={t(jobAbout[job.job])}>{t(jobTips[job.job])}</InfoTip>
          </div>
          <p id={`${card}-hint`} className="text-muted-foreground mt-0.5 text-xs">
            {t(jobBlurbs[job.job])}
          </p>
          <HowItWorks label={t(jobHow[job.job])}>
            {(Object.keys(jobRules) as (keyof typeof jobRules)[])
              .filter((id) => id.startsWith(`${job.job}/`))
              .map((id) => (
                <li key={id}>{t(jobRules[id])}</li>
              ))}
          </HowItWorks>
        </div>
        {job.always_scheduled ? (
          <span className="text-muted-foreground shrink-0 text-xs">{t("maintenance.schedule.always")}</span>
        ) : (
          <div className="ml-auto flex flex-wrap items-center justify-end gap-x-2 gap-y-1">
            <Locked locked={locked} />
            <label htmlFor={id} className="text-muted-foreground flex items-center gap-2 text-xs">
              {t("maintenance.schedule.toggle")}
              {/* Every job has this switch, so its name says which job runs daily. */}
              <Switch
                id={id}
                aria-label={t(jobSchedule[job.job])}
                checked={scheduled}
                disabled={locked || ((!!job.unavailable_reason || !!runWaits) && !scheduled)}
                onCheckedChange={onScheduled}
              />
            </label>
          </div>
        )}
      </div>
      {children}

      <div className="space-y-3 border-t px-4 py-3">
        {mine ? (
          <div className="space-y-1.5">
            <div className="flex items-center justify-between gap-2 text-xs">
              <span className="flex items-center gap-2">
                <Loader2 className="text-primary size-3.5 animate-spin" />
                {/* One flex item, like the text it replaces. */}
                <span>
                  {mine.dry_run ? (
                    <Trans i18nKey="maintenance.job.dry_run_step" values={{ step: mine.step }} components={{ step: <span lang="en" /> }} />
                  ) : (
                    <Step live={mine} />
                  )}
                </span>
              </span>
              <span className="text-muted-foreground tabular-nums">
                {progress(job.job, mine)}
              </span>
            </div>
            <div className="bg-muted h-1.5 overflow-hidden rounded-full">
              <div
                className={mine.total ? "bg-primary h-full transition-[width]" : "bg-primary/40 h-full w-1/3 motion-safe:animate-pulse"}
                style={mine.total ? { width: `${(mine.done / mine.total) * 100}%` } : undefined}
              />
            </div>
          </div>
        ) : r ? (
          <div className="space-y-1 text-xs">
            <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
              <Status tone={outcomeTones[r.outcome]}>{t(outcomeLabels[r.outcome])}</Status>
              {r.dry_run && <Badge variant="outline">{t("maintenance.job.dry_run_badge")}</Badge>}
              <span className="text-muted-foreground" title={stamp(r.finished_ms)}>
                {ago(r.finished_ms)}
              </span>
            </div>
            <p className={r.outcome === "stopped" ? "text-destructive" : "text-muted-foreground"}>{summary(t, r)}</p>
            {r.outcome === "stopped" && r.reason && (
              <p lang="en" className="text-muted-foreground font-mono break-words">
                {r.reason}
              </p>
            )}
            {r.warnings.map((w) => (
              <p key={w} className="text-warning-text flex items-start gap-1.5">
                <TriangleAlert className="mt-px size-3.5 shrink-0" />
                <span lang="en">{w}</span>
              </p>
            ))}
          </div>
        ) : job.unavailable_reason ? (
          <p lang="en" className="text-muted-foreground text-xs">
            {job.unavailable_reason}
          </p>
        ) : (
          <p className="text-muted-foreground text-xs">{t("maintenance.job.not_run")}</p>
        )}
        {start.isError && <Failure error={start.error} />}

        <div className="flex flex-wrap items-center gap-2">
          {mine ? (
            <Button type="button" variant="outline" size="sm" disabled={cancel.isPending} onClick={() => cancel.mutate()}>
              {t("common.cancel")}
            </Button>
          ) : (
            <>
              {/* The reason a command waits shows as text on the card, not in a hover title. */}
              {job.has_dry_run && (
                <Button type="button" variant="outline" size="sm" disabled={busy || waits} onClick={() => start.mutate(true)}>
                  {t("maintenance.job.dry_run")}
                </Button>
              )}
              {busy || runWait ? (
                <Button type="button" variant="outline" size="sm" disabled>
                  {t("maintenance.job.run_now")}
                </Button>
              ) : isTyped(job.job) ? (
                <Button type="button" variant="outline" size="sm" onClick={() => setDeleting(true)}>
                  {t("maintenance.job.run_now")}
                </Button>
              ) : (
                <ConfirmButton
                  variant="outline"
                  confirmVariant={deletesNothing.has(job.job) ? "default" : "destructive"}
                  label={t("maintenance.job.run_now")}
                  title={t(jobRunNow[job.job])}
                  message={
                    <>
                      {t(jobConfirms[job.job])}
                      {confirmNote}
                    </>
                  }
                  confirm={t("maintenance.job.run_now")}
                  onConfirm={() => start.mutate(false)}
                />
              )}
            </>
          )}
          {r && r.unlinked > 0 && !mine && (
            <Button type="button" variant={reviewable(r) ? "outline" : "ghost"} size="sm" onClick={() => setReviewing(true)}>
              {reviewable(r)
                ? t("maintenance.job.review")
                : job.job === "remove-unread-downloads"
                  ? t("maintenance.job.downloads")
                  : t("maintenance.job.files")}
            </Button>
          )}
          <Button type="button" variant="ghost" size="sm" className="ml-auto" asChild>
            <Link to={`/system?task=${job.job}`}>
              <ScrollText /> {t("maintenance.job.logs")}
            </Link>
          </Button>
        </div>
        {other && <p className="text-muted-foreground text-xs">{t("maintenance.job.waits_for_other")}</p>}
        {/* Without a report the status line above already shows the reason. */}
        {!mine && r && job.unavailable_reason && (
          <p lang="en" className="text-muted-foreground text-xs break-words">
            {job.unavailable_reason}
          </p>
        )}
      </div>
      {unsaved && !mine && !job.unavailable_reason && (
        <p className="text-muted-foreground -mt-1 px-4 pb-3 text-xs">{t("maintenance.job.save_first_to_run")}</p>
      )}
      {reviewing && <ReportDialog job={job.job} busy={busy} unsaved={!!unsaved} onClose={() => setReviewing(false)} />}
      {isTyped(job.job) && (
        <TextConfirmDialog
          open={deleting}
          onOpenChange={setDeleting}
          title={t(typedTitles[job.job])}
          message={t(jobConfirms[job.job])}
          expected={t(typedWords[job.job])}
          confirm={t(typedConfirms[job.job])}
          onConfirm={() => start.mutate(false)}
        />
      )}
    </SettingGroup>
  );
}

/** Unlinked files a review removes when confirmed; the rest start or keep their wait. */
const dueNow = (r: Report) => r.unlinked - r.deferred;

/** The review button: which files go on the click, which are scheduled. */
function reviewAction(t: TFunction, r: Report): string {
  const now = dueNow(r);
  if (!now) return t("maintenance.review.schedule", { count: r.deferred });
  if (!r.deferred) return t("maintenance.review.remove_now", { count: now });
  return t("maintenance.review.remove_now_schedule", { count: now, later: r.deferred });
}

/** What confirming a review does to each group of files. */
function reviewNote(t: TFunction, r: Report): string {
  const now = dueNow(r);
  const sentences = [];
  if (now) sentences.push(t("maintenance.review.note_now", { count: now }));
  if (r.deferred) sentences.push(t("maintenance.review.note_later", { count: r.deferred }));
  return sentences.join(" ");
}

/**
 * How many items confirming a review deletes now. Zero when it only schedules removals, which deletes nothing yet,
 * so it needs no typed confirmation.
 */
function removedNow(job: Job, r: Report): number {
  return waitsForFiles(job) ? dueNow(r) : r.unlinked;
}

/** The confirm button of a review, which the typed confirmation repeats. */
function reviewLabel(t: TFunction, job: Job, r: Report): string {
  if (waitsForFiles(job)) return reviewAction(t, r);
  if (job === "remove-dead-links") return t("maintenance.report.remove_links", { count: r.unlinked });
  return t("maintenance.report.remove_downloads", { count: r.unlinked });
}

/** The typed confirmation of a review that deletes now: title and what cannot be undone. */
function reviewConfirm(t: TFunction, job: Job, r: Report): { title: string; message: ReactNode } {
  const count = removedNow(job, r);
  if (job === "remove-dead-links") {
    return { title: t("maintenance.report.confirm.title_links", { count }), message: t("maintenance.report.confirm.links") };
  }
  if (job === "remove-unread-downloads") {
    return { title: t("maintenance.report.confirm.title_downloads", { count }), message: t("maintenance.report.confirm.downloads") };
  }
  return {
    title: t("maintenance.report.confirm.title_files", { count }),
    message: (
      <>
        {reviewNote(t, r)}
        <span className="mt-2 block">{t("maintenance.report.confirm.files")}</span>
      </>
    ),
  };
}

/** How many items a report lists. Only jobs that find files, downloads or links have a report to review. */
function reportTotal(t: TFunction, job: Job, count: number): string {
  if (job === "remove-dead-links") return t("maintenance.report.total_links", { count });
  if (job === "remove-unread-downloads") return t("maintenance.report.total_downloads", { count });
  return t("maintenance.report.total_files", { count });
}

function ReportDialog({ job, busy, unsaved, onClose }: { job: Job; busy: boolean; unsaved: boolean; onClose: () => void }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [offset, setOffset] = useState(0);
  const page = useQuery({
    queryKey: ["maintenance", "report", job, offset],
    queryFn: () =>
      body(api.GET("/api/v1/maintenance/{job}/report", { params: { path: { job }, query: { offset, limit: PAGE } } })),
    placeholderData: keepPreviousData,
  });
  const done = (view?: View) => {
    if (view) client.setQueryData<View>(["maintenance"], view);
    else void client.invalidateQueries({ queryKey: ["maintenance"] });
    onClose();
  };
  const confirm = useMutation({
    mutationFn: (at_ms: number) => body(api.POST("/api/v1/maintenance/{job}/report/confirm", { params: { path: { job } }, body: { at_ms } })),
    onSuccess: (view) => done(view),
  });
  /** The report as shown when the typed confirmation opened, so a newer report cannot change what is confirmed. */
  const [asked, setAsked] = useState<Report | null>(null);
  const dismiss = useMutation({
    mutationFn: () => body(api.DELETE("/api/v1/maintenance/{job}/report", { params: { path: { job } } })),
    onSuccess: () => done(),
  });
  const p = page.data;
  const r = p?.report;
  const links = job === "remove-dead-links";
  const unlinked = waitsForFiles(job);

  return (
    <Dialog open onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="sm:max-w-3xl">
        <DialogHeader>
          <DialogTitle>{t(jobTitles[job])}</DialogTitle>
          <DialogDescription>{r ? summary(t, r) : t("maintenance.report.loading")}</DialogDescription>
        </DialogHeader>
        {page.isError ? (
          <Alert variant="destructive">
            <CircleAlert />
            <AlertDescription lang="en">{page.error.message}</AlertDescription>
          </Alert>
        ) : p && r ? (
          <div className="min-w-0 space-y-3">
            <Panel className="max-h-[50vh] overflow-auto">
              <ul className="divide-y text-xs">
                {p.files.map((f) => (
                  <li key={f.path} className="flex items-center gap-3 px-3 py-1.5">
                    <span className="min-w-0 flex-1 truncate font-mono" title={f.path}>
                      {f.path}
                    </span>
                    {f.removed && <Badge variant="outline">{t("maintenance.report.removed")}</Badge>}
                    {unlinked && !f.removed && (
                      <span
                        className="text-muted-foreground shrink-0"
                        title={f.removable_ms && f.removable_ms > Date.now() ? stamp(f.removable_ms) : undefined}
                      >
                        {!f.removable_ms
                          ? t("maintenance.report.not_seen")
                          : f.removable_ms > Date.now()
                            ? t("maintenance.report.removable_in", { time: ago(f.removable_ms) })
                            : t("maintenance.report.removable")}
                      </span>
                    )}
                    {links ? (
                      <span className="text-muted-foreground max-w-40 shrink-0 truncate" title={t("maintenance.report.arrs")}>
                        {f.arrs.join(", ") || t("maintenance.report.no_arr")}
                      </span>
                    ) : (
                      <span
                        className="text-muted-foreground shrink-0 tabular-nums"
                        title={t("maintenance.report.added", { time: stamp(f.created_ms) })}
                      >
                        {bytes(f.size_bytes)}
                      </span>
                    )}
                  </li>
                ))}
              </ul>
            </Panel>
            <div className="flex items-center justify-between gap-2">
              <span className="text-muted-foreground text-xs tabular-nums">
                {reportTotal(t, job, p.total)}
                {!links && ` · ${bytes(r.unlinked_bytes)}`}
              </span>
              <Pager offset={offset} more={offset + PAGE < p.total} onChange={setOffset} />
            </div>
            {unlinked && reviewable(r) && (
              <p className="text-muted-foreground text-xs">{reviewNote(t, r)}</p>
            )}
            {job === "remove-unread-downloads" && reviewable(r) && (
              <p className="text-muted-foreground text-xs">{t("maintenance.report.unread_confirm_note")}</p>
            )}
            {unsaved && reviewable(r) && <p className="text-muted-foreground text-xs">{t("maintenance.report.save_first")}</p>}
            {confirm.isError && (
              <p role="alert" lang="en" className="text-destructive text-xs break-words">
                {confirm.error.message}
              </p>
            )}
            {dismiss.isError && (
              <p role="alert" lang="en" className="text-destructive text-xs break-words">
                {dismiss.error.message}
              </p>
            )}
          </div>
        ) : (
          <p className="text-muted-foreground flex items-center gap-2">
            <Loader2 className="size-4 animate-spin" /> {t("common.loading")}
          </p>
        )}
        <DialogFooter>
          <Button variant="ghost" className="sm:mr-auto" disabled={dismiss.isPending} onClick={() => dismiss.mutate()}>
            {t("maintenance.report.dismiss")}
          </Button>
          <Button variant="outline" onClick={onClose}>
            {t("common.close")}
          </Button>
          {r && reviewable(r) && (
            <Button
              variant="destructive"
              disabled={busy || unsaved || confirm.isPending}
              // Deleting now asks for the typed count; scheduling only deletes nothing yet.
              onClick={() => (removedNow(job, r) > 0 ? setAsked(r) : confirm.mutate(r.at_ms))}
            >
              {confirm.isPending && <Loader2 className="animate-spin" />}
              {reviewLabel(t, job, r)}
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
      {asked && (
        <TextConfirmDialog
          open
          onOpenChange={(open) => !open && setAsked(null)}
          {...reviewConfirm(t, job, asked)}
          expected={String(removedNow(job, asked))}
          confirm={reviewLabel(t, job, asked)}
          onConfirm={() => confirm.mutate(asked.at_ms)}
        />
      )}
    </Dialog>
  );
}

/** What a finished run removed, found or wrote, for the run history. Details join with " · ". */
function amount(t: TFunction, run: Schemas["MaintenanceRun"]): string {
  const waiting =
    waitsForFiles(run.job) && !run.dry_run && run.outcome !== "held" && run.deferred
      ? t("maintenance.runs.waiting", { count: run.deferred })
      : "";
  if (run.job === "fetch-recovery-data") {
    const parts = { count: run.files, size: bytes(run.bytes) };
    return run.dry_run ? t("maintenance.runs.recovery_estimate", parts) : t("maintenance.runs.recovery_saved", parts);
  }
  if (!run.files) return waiting;
  const size = bytes(run.bytes);
  if (run.job === "backup-database") return t("maintenance.runs.wrote", { size });
  if (run.job === "compact-database") return t("maintenance.runs.databases", { count: run.files, size });
  if (run.job === "remove-dead-links") return t("maintenance.runs.links", { count: run.files });
  if (run.job === "remove-unread-downloads") return t("maintenance.runs.downloads", { count: run.files, size });
  const files = t("maintenance.runs.files", { count: run.files, size });
  return waiting ? `${files} · ${waiting}` : files;
}

/** Runs shown at first and added by each Show more (DESIGN.md › Tables › Feeds). */
const RUN_ROWS = 10;

function Runs({ runs }: { runs: Schemas["MaintenanceRun"][] }) {
  const { t } = useTranslation();
  const [limit, setLimit] = useState(RUN_ROWS);
  return (
    <div className="space-y-3">
      <h3 className="font-medium">{t("maintenance.runs.title")}</h3>
      {runs.length === 0 ? (
        <p className="text-muted-foreground text-xs">{t("maintenance.runs.empty")}</p>
      ) : (
        <Panel className="@container">
          <ul className="divide-y text-xs">
            {runs.slice(0, limit).map((run) => (
              <li key={`${run.job}-${run.started_ms}`} className="grid grid-cols-[1fr_auto] gap-x-3 gap-y-0.5 px-3 py-2 @2xl:grid-cols-[10rem_1fr_auto_auto]">
                <span className="text-muted-foreground tabular-nums" title={stamp(run.started_ms)}>
                  {ago(run.started_ms)}
                </span>
                <span className="order-first col-span-2 min-w-0 truncate @2xl:order-none @2xl:col-span-1">
                  {t(jobTitles[run.job])}
                  <span className="text-muted-foreground">
                    {" "}
                    · {t(triggers[run.trigger])}
                    {run.dry_run && <> · {t("maintenance.runs.dry_run")}</>}
                  </span>
                </span>
                <span className="text-muted-foreground tabular-nums">
                  {amount(t, run)}
                </span>
                <span>
                  <Status tone={outcomeTones[run.outcome]}>{t(outcomeLabels[run.outcome])}</Status>
                </span>
                {run.reason && (
                  <p lang="en" className="text-muted-foreground col-span-full font-mono break-words">
                    {run.reason}
                  </p>
                )}
              </li>
            ))}
          </ul>
        </Panel>
      )}
      {runs.length > RUN_ROWS && (
        <div className="text-muted-foreground flex items-center justify-end gap-2 text-xs">
          <span className="tabular-nums">{t("maintenance.runs.shown", { shown: Math.min(limit, runs.length), total: runs.length })}</span>
          {limit > RUN_ROWS && (
            <Button type="button" variant="ghost" size="sm" onClick={() => setLimit(RUN_ROWS)}>
              {t("common.show_fewer")}
            </Button>
          )}
          {limit < runs.length && (
            <Button type="button" variant="outline" size="sm" onClick={() => setLimit((n) => n + RUN_ROWS)}>
              {t("common.show_more")}
            </Button>
          )}
        </div>
      )}
    </div>
  );
}

/** The running maintenance job in the sidebar, from the live view. */
export function MaintenanceNow({ live }: { live: Schemas["LiveMaintenance"] }) {
  const { t } = useTranslation();
  const amount = live.total ? pct(Math.round((live.done / live.total) * 100)) : progress(live.job, live);
  const title = t(jobTitles[live.job]);
  return (
    <Link
      to={live.job === "backup-database" ? "/settings/backups" : "/settings/maintenance"}
      className="hover:bg-sidebar-accent/60 flex items-center gap-2 rounded-md px-2 py-1.5 text-xs"
    >
      <Loader2 className="text-primary size-3.5 shrink-0 animate-spin" />
      <span className="min-w-0 flex-1" title={`${title} · ${live.step}`}>
        {title}
        <span lang="en" className="text-muted-foreground block">
          {live.step}
        </span>
      </span>
      {amount && <span className="text-muted-foreground shrink-0 tabular-nums">{amount}</span>}
    </Link>
  );
}
