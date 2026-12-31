import { type QueryClient, type UseQueryResult, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Loader2, Pause, Play, TriangleAlert } from "lucide-react";
import { type ReactNode, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { toast } from "sonner";
import { api, body, type Schemas } from "./api/client";
import { ago, bytes, duration, num, stamp } from "./format";
import type { MessageKey } from "./i18n";
import { BUCKET_EXPERIMENT } from "./par2-bucket";
import { JobProgress } from "./progress";
import { useSettings } from "./settings";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { ConfirmButton, Failure, InfoTip, inlineLink, keepFocus, Loading, NotRefreshed, ReadFailure, Status, type Tone, useReadFailed } from "./ui";
import {
  type Access,
  type BucketStatus,
  JOBS_UPLOADS_POLL_MS,
  access,
  bucketKey,
  bucketPoll,
  problem,
  unreadable,
  uploading,
} from "./repair-bucket";

/** Job states as the server names them. */
export const Par2State = {
  Queued: "queued",
  Running: "running",
  Available: "available",
  Verified: "verified",
  Repaired: "repaired",
  Deferred: "deferred",
  Damaged: "damaged",
  Unavailable: "unavailable",
  Failed: "failed",
  Cancelled: "cancelled",
} as const;

type Par2StateName = (typeof Par2State)[keyof typeof Par2State];

/**
 * One complete message for each kind of job and known state, so a translator can choose the
 * state's form for each sentence. A state the UI does not know yet shows as the server sends it.
 */
/** "Availability: running". */
const verifyStatus: Record<Par2StateName, MessageKey> = {
  queued: "par2.status.verify.queued",
  running: "par2.status.verify.running",
  available: "par2.status.verify.available",
  verified: "par2.status.verify.verified",
  repaired: "par2.status.verify.repaired",
  deferred: "par2.status.verify.deferred",
  damaged: "par2.status.verify.damaged",
  unavailable: "par2.status.verify.unavailable",
  failed: "par2.status.verify.failed",
  cancelled: "par2.status.verify.cancelled",
};

/** "PAR2 repair: running". */
const repairStatus: Record<Par2StateName, MessageKey> = {
  queued: "par2.status.repair.queued",
  running: "par2.status.repair.running",
  available: "par2.status.repair.available",
  verified: "par2.status.repair.verified",
  repaired: "par2.status.repair.repaired",
  deferred: "par2.status.repair.deferred",
  damaged: "par2.status.repair.damaged",
  unavailable: "par2.status.repair.unavailable",
  failed: "par2.status.repair.failed",
  cancelled: "par2.status.repair.cancelled",
};

/** "Availability for <file>: running". */
const verifyAnnouncement: Record<Par2StateName, MessageKey> = {
  queued: "par2.announce.verify.queued",
  running: "par2.announce.verify.running",
  available: "par2.announce.verify.available",
  verified: "par2.announce.verify.verified",
  repaired: "par2.announce.verify.repaired",
  deferred: "par2.announce.verify.deferred",
  damaged: "par2.announce.verify.damaged",
  unavailable: "par2.announce.verify.unavailable",
  failed: "par2.announce.verify.failed",
  cancelled: "par2.announce.verify.cancelled",
};

/** "PAR2 repair for <file>: running". */
const repairAnnouncement: Record<Par2StateName, MessageKey> = {
  queued: "par2.announce.repair.queued",
  running: "par2.announce.repair.running",
  available: "par2.announce.repair.available",
  verified: "par2.announce.repair.verified",
  repaired: "par2.announce.repair.repaired",
  deferred: "par2.announce.repair.deferred",
  damaged: "par2.announce.repair.damaged",
  unavailable: "par2.announce.repair.unavailable",
  failed: "par2.announce.repair.failed",
  cancelled: "par2.announce.repair.cancelled",
};

const known = (state: string): state is Par2StateName => Object.hasOwn(verifyStatus, state);

const english = { state: <span lang="en" /> };
const serverReason = { reason: <span lang="en" /> };

const cleanupRead = {
  previous_sqlite: "par2.cleanup_paused.read_previous_sqlite",
  cutover: "par2.cleanup_paused.read_cutover",
  undo: "par2.cleanup_paused.read_undo",
} as const satisfies Record<Schemas["RollbackDatabase"], MessageKey>;

const cleanupSync = {
  previous_sqlite: "par2.cleanup_paused.sync_previous_sqlite",
  cutover: "par2.cleanup_paused.sync_cutover",
  undo: "par2.cleanup_paused.sync_undo",
} as const satisfies Record<Schemas["RollbackDatabase"], MessageKey>;

const cleanupResolve: Record<Schemas["CleanupResolution"], MessageKey> = {
  database_settings: "par2.cleanup_paused.resolve_database",
  backup_settings: "par2.cleanup_paused.resolve_backups",
  manual: "par2.cleanup_paused.resolve_manual",
  directory_sync: "par2.cleanup_paused.resolve_sync",
};

const code = { code: <code className="break-all" /> };

/**
 * Why repair cleanup is paused and how to resolve it. `here` hides the button to the settings page the user is
 * already on (Settings › Database and Settings › Backups repeat this alert).
 */
export function CleanupPaused({ pause, here }: { pause: Schemas["RepairCleanupPause"]; here?: boolean }) {
  const { t } = useTranslation();
  const summary = pause.resolution === "directory_sync" ? cleanupSync[pause.database] : cleanupRead[pause.database];
  return (
    <Alert>
      <TriangleAlert className="text-warning-text" />
      <AlertTitle>{t("par2.cleanup_paused.title")}</AlertTitle>
      <AlertDescription className="space-y-2">
        <p>
          <Trans i18nKey={summary} values={{ path: pause.path }} components={code} />
        </p>
        <p lang="en" className="font-mono text-xs break-words">
          {pause.reason}
        </p>
        <p>{t(cleanupResolve[pause.resolution])}</p>
        {!here && pause.resolution === "database_settings" && (
          <Button asChild variant="outline" size="sm">
            <Link to="/settings/database">{t("par2.cleanup_paused.open_database")}</Link>
          </Button>
        )}
        {!here && pause.resolution === "backup_settings" && (
          <Button asChild variant="outline" size="sm">
            <Link to="/settings/backups">{t("par2.cleanup_paused.open_backups")}</Link>
          </Button>
        )}
      </AlertDescription>
    </Alert>
  );
}

/** "Availability: running", without the reason. */
function JobState({ job }: { job: Schemas["Par2Job"] }) {
  const { t } = useTranslation();
  const { state } = job;
  if (job.verify_only) {
    return known(state) ? (
      t(verifyStatus[state])
    ) : (
      <Trans i18nKey="par2.status.verify_unknown" values={{ state }} components={english} />
    );
  }
  return known(state) ? (
    t(repairStatus[state])
  ) : (
    <Trans i18nKey="par2.status.repair_unknown" values={{ state }} components={english} />
  );
}

/**
 * The live phase, then the saved reason, both the server's English. While a job runs its reason is from an earlier
 * attempt, except when it reports a pending FUSE refresh.
 */
function JobDetail({ job, className }: { job: Schemas["Par2Job"]; className: string }) {
  const running = job.state === Par2State.Running;
  return (
    <>
      {running && job.phase && (
        <span lang="en" className={className}>
          {job.phase}
        </span>
      )}
      {job.reason &&
        (running && !job.refresh_pending ? (
          <span className={className}>
            <Trans i18nKey="par2.previous_attempt" values={{ reason: job.reason }} components={serverReason} />
          </span>
        ) : (
          <span lang="en" className={className}>
            {job.reason}
          </span>
        ))}
    </>
  );
}

const PENDING: readonly string[] = [Par2State.Queued, Par2State.Running, Par2State.Deferred];

const pending = (job?: Schemas["Par2Job"] | null) => !!job && PENDING.includes(job.state);
const watching = (job?: Schemas["Par2Job"] | null) => pending(job) || job?.refresh_pending === true;
/** A pending refresh outlives stale repair coverage, so the status reports it on its own too. */
const refreshing = (status?: Schemas["Par2Status"]) => watching(status?.repair) || status?.refresh_pending === true;

/** What each step of a repair counts, for its current PAR2 set. */
const phaseCount: Record<Schemas["Par2ProgressUnit"], MessageKey> = {
  posted_files: "par2.phase_count.posted_files",
  slices: "par2.phase_count.slices",
  recovery_rows: "par2.phase_count.recovery_rows",
  input_slices: "par2.phase_count.input_slices",
  verified_files: "par2.phase_count.verified_files",
};

/** "12 of 27 slices checked". Nothing for a step without a known count. */
function PhaseCount({ job }: { job: Schemas["Par2Job"] }) {
  const { t } = useTranslation();
  const { progress } = job;
  if (job.state !== Par2State.Running || job.verify_only || !job.phase || !progress) return null;
  const { unit, completed, total } = progress;
  if (!Object.hasOwn(phaseCount, unit) || !(total > 0 && completed >= 0 && completed <= total)) return null;
  return <span className="tabular-nums">{t(phaseCount[unit], { count: total, completed })}</span>;
}

/** What the current PAR2 set of a running repair still needs. An unknown estimate says so, since zero is a result. */
function Assessment({ job }: { job: Schemas["Par2Job"] }) {
  const { t } = useTranslation();
  const { assessment } = job;
  if (job.state !== Par2State.Running || job.verify_only || !job.phase || !assessment) return null;
  const { affected_slices, selected_rows, estimated_remaining_source_bytes: left } = assessment;
  return (
    <>
      <span className="tabular-nums">{t("par2.assessment.affected_slices", { count: affected_slices })}</span>
      {affected_slices > 0 && job.progress?.unit !== "recovery_rows" && (
        <span className="tabular-nums">{t("par2.assessment.selected_rows", { count: selected_rows })}</span>
      )}
      <span className="tabular-nums">
        {left == null
          ? t("par2.assessment.source_left_unknown")
          : t("par2.assessment.source_left", { size: bytes(left) })}
      </span>
    </>
  );
}

/** What a job has counted so far. */
function JobCounts({ job }: { job: Schemas["Par2Job"] }) {
  const { t } = useTranslation();
  const transferred = bytes(job.transferred_bytes);
  return (
    <>
      <PhaseCount job={job} />
      <Assessment job={job} />
      {job.transferred_bytes > 0 && (
        <span>
          {job.verify_only
            ? t("par2.progress.read_for_checks", { size: transferred })
            : t("par2.progress.decoded_from_providers", { size: transferred })}
        </span>
      )}
      {job.verify_only && job.total_articles > 0 && (
        <span>{t("par2.progress.articles_checked", { count: job.total_articles, checked: job.checked_articles })}</span>
      )}
      {!job.verify_only && job.completed_requests > 0 && (
        <>
          <span className="flex items-center gap-1.5">
            {t("par2.progress.read_requests", { count: job.completed_requests })}
            <InfoTip label={t("par2.progress.read_requests_about")}>{t("par2.progress.read_requests_tip")}</InfoTip>
          </span>
          <span>{t("par2.progress.misses", { count: job.missing_requests })}</span>
        </>
      )}
      {job.stored_bytes > 0 && <span>{t("par2.progress.saved", { size: bytes(job.stored_bytes) })}</span>}
      {job.verified_bytes > 0 && <span>{t("par2.progress.verified", { size: bytes(job.verified_bytes) })}</span>}
      {job.state !== Par2State.Running && job.duration_ms > 0 && <span>{duration(Math.ceil(job.duration_ms / 1000))}</span>}
      <span>{t("par2.progress.attempts", { attempts: job.attempts })}</span>
      {job.state === Par2State.Deferred && <span>{t("par2.progress.retry_after", { time: stamp(job.next_at) })}</span>}
    </>
  );
}

const jobTones: Record<Par2StateName, Tone> = {
  queued: "muted",
  running: "primary",
  available: "success",
  verified: "success",
  repaired: "success",
  deferred: "warning",
  damaged: "destructive",
  unavailable: "destructive",
  failed: "destructive",
  cancelled: "muted",
};

/** One job: its state, what it does now and its numbers. The Health list and the file details show it the same way. */
function JobRow({
  job,
  name,
  cancel,
  busy,
  onCancel,
}: {
  job: Schemas["Par2Job"];
  name?: ReactNode;
  cancel: string;
  busy: boolean;
  onCancel: () => void;
}) {
  const { t } = useTranslation();
  const counts = <JobCounts job={job} />;
  return (
    <div className="space-y-1.5 text-xs">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        {name && <div className="min-w-0 flex-1 basis-48 text-sm break-all">{name}</div>}
        <Status tone={known(job.state) ? jobTones[job.state] : "muted"}>
          <span>
            <JobState job={job} />
          </span>
        </Status>
        {pending(job) && (
          <Button ref={keepFocus} type="button" variant="outline" size="xs" disabled={busy} onClick={onCancel}>
            {cancel}
          </Button>
        )}
      </div>
      {job.state === Par2State.Running ? (
        <>
          <JobProgress
            label={t("par2.jobs.current")}
            step={<span lang="en">{job.phase}</span>}
            // Reconstruction has no total for the whole job, so its count is of the current step only (DESIGN.md › PAR2 work).
            percent={job.verify_only && job.total_articles > 0 ? Math.min(100, (job.checked_articles / job.total_articles) * 100) : undefined}
            aside={job.duration_ms > 0 ? t("progress.elapsed", { time: duration(Math.ceil(job.duration_ms / 1000)) }) : undefined}
          >
            {counts}
          </JobProgress>
          <JobDetail job={{ ...job, phase: null }} className="text-muted-foreground block break-words" />
        </>
      ) : (
        <>
          <JobDetail job={job} className="text-muted-foreground block break-words" />
          <div aria-live="off" className="text-muted-foreground flex flex-wrap gap-x-3 gap-y-1 tabular-nums">
            {counts}
          </div>
        </>
      )}
    </div>
  );
}

/**
 * Coverage problems with their own sentence. The mapping line tells `unknown_mapping`, and the
 * failed copy count tells `copy_failed`.
 */
const coverageIssues = {
  bucket_detached: "par2.coverage.issue.bucket_detached",
  bucket_off: "par2.coverage.issue.bucket_off",
  bucket_unavailable: "par2.coverage.issue.bucket_unavailable",
  conflicting_repairs: "par2.coverage.issue.conflicting_repairs",
} as const satisfies Partial<Record<Schemas["CoverageIssue"], MessageKey>>;

type CoverageProblem = keyof typeof coverageIssues;

const indexStates: Record<Schemas["IndexState"], MessageKey> = {
  saved: "par2.coverage.index.saved",
  elsewhere: "par2.coverage.index.elsewhere",
  missing: "par2.coverage.index.missing",
};

/** A sentence with a warning icon that wraps on narrow screens. */
function Warning({ children }: { children: ReactNode }) {
  return (
    <p className="flex gap-1.5">
      <TriangleAlert className="text-warning-text mt-px size-3.5 shrink-0" aria-hidden />
      <span className="min-w-0">{children}</span>
    </p>
  );
}

/**
 * Where the saved repairs this file reads are kept now, from the local catalog. A past job is
 * not coverage, and saved repairs promise neither a readable file nor a later repair.
 */
function Coverage({ coverage, hasRepairJob }: { coverage: Schemas["RepairCoverage"]; hasRepairJob: boolean }) {
  const { t } = useTranslation();
  const { mapping } = coverage;
  const issues = coverage.issues.filter((issue): issue is CoverageProblem => Object.hasOwn(coverageIssues, issue));
  // Sets with nothing saved stay quiet: without saved PAR2 data they say nothing about this file.
  const sets = coverage.sets.some((set) => set.index !== "missing" || set.recovery_packets > 0) ? coverage.sets : [];
  const articles = coverage.local_only + coverage.both + coverage.bucket_only + coverage.detached;
  // Without any bucket copy, problem or saved set, the split by place is noise.
  const bucket =
    coverage.both + coverage.bucket_only + coverage.detached + coverage.failed > 0 ||
    coverage.depends_on_bucket ||
    coverage.last_verified_at != null ||
    issues.some((issue) => issue !== "conflicting_repairs") ||
    sets.length > 0;
  if (mapping === "complete" && articles === 0 && issues.length === 0 && sets.length === 0 && !hasRepairJob) return null;
  return (
    <div className="text-muted-foreground space-y-1 text-xs">
      <p className="text-foreground font-medium">{t("par2.coverage.title")}</p>
      {mapping === "unknown" ? (
        <Warning>{t("par2.coverage.mapping_unknown")}</Warning>
      ) : (
        <>
          {articles === 0 ? (
            mapping === "complete" && <p>{t("par2.coverage.none")}</p>
          ) : (
            <div className="flex flex-wrap gap-x-3 gap-y-1">
              {bucket ? (
                <>
                  {coverage.local_only > 0 && <span>{t("par2.coverage.local_only", { count: coverage.local_only })}</span>}
                  {coverage.both > 0 && <span>{t("par2.coverage.both", { count: coverage.both })}</span>}
                  {coverage.bucket_only > 0 && <span>{t("par2.coverage.bucket_only", { count: coverage.bucket_only })}</span>}
                  {coverage.detached > 0 && <span>{t("par2.coverage.detached", { count: coverage.detached })}</span>}
                </>
              ) : (
                <span>{t("par2.coverage.on_disk", { count: coverage.local_only })}</span>
              )}
            </div>
          )}
          {mapping === "partial" && <Warning>{t("par2.coverage.mapping_partial", { count: coverage.unknown_articles })}</Warning>}
          {coverage.failed > 0 && <Warning>{t("par2.coverage.failed", { count: coverage.failed })}</Warning>}
          {coverage.depends_on_bucket && <p>{t("par2.coverage.depends_on_bucket")}</p>}
          {coverage.last_verified_at != null && (
            <p title={stamp(coverage.last_verified_at)}>{t("par2.coverage.last_verified", { time: ago(coverage.last_verified_at) })}</p>
          )}
        </>
      )}
      {issues.map((issue) => (
        <Warning key={issue}>{t(coverageIssues[issue])}</Warning>
      ))}
      {sets.length > 0 && (
        <ul className="space-y-1">
          {sets.map((set, i) => (
            // Sets carry no ID the UI may show; their order is the file's.
            <li key={i} className="flex flex-wrap gap-x-3 gap-y-1">
              <span className="text-foreground">{t("par2.coverage.set", { number: i + 1 })}</span>
              <span>{t(indexStates[set.index])}</span>
              {set.index_verified_at != null && (
                <span title={stamp(set.index_verified_at)}>{t("par2.coverage.index_verified", { time: ago(set.index_verified_at) })}</span>
              )}
              <span>{t("par2.coverage.recovery_packets", { saved: set.recovery_packets, count: set.recovery_target })}</span>
            </li>
          ))}
          {coverage.posted_files_without_set > 0 && (
            <li>{t("par2.coverage.without_set", { count: coverage.posted_files_without_set })}</li>
          )}
        </ul>
      )}
    </div>
  );
}

const accessLabels: Record<Access, MessageKey> = {
  experiment_off: "par2.bucket.access.experiment_off",
  off: "par2.bucket.access.off",
  unbound: "par2.bucket.access.unbound",
  reconnect: "par2.bucket.access.reconnect",
  connecting: "par2.bucket.access.connecting",
  uploading: "par2.bucket.access.uploading",
  paused: "par2.bucket.access.paused",
  needs_write_test: "par2.bucket.access.needs_write_test",
  unavailable: "par2.bucket.access.unavailable",
  mismatch: "par2.bucket.access.mismatch",
};

const accessTones: Record<Access, Tone> = {
  experiment_off: "warning",
  off: "warning",
  unbound: "muted",
  reconnect: "warning",
  connecting: "muted",
  uploading: "success",
  paused: "warning",
  needs_write_test: "warning",
  unavailable: "destructive",
  mismatch: "destructive",
};

/** What the state means and what to do. The experiment link and the problem have their own lines. */
const accessDetails = {
  unbound: "par2.bucket.detail.unbound",
  reconnect: "par2.bucket.detail.reconnect",
  paused: "par2.bucket.detail.paused",
  needs_write_test: "par2.bucket.detail.needs_write_test",
  unavailable: "par2.bucket.detail.unavailable",
  mismatch: "par2.bucket.detail.mismatch",
} as const satisfies Partial<Record<Access, MessageKey>>;

/** The server's reasons, from the same list as the connection test. */
const problems = {
  settings: "par2.bucket.problem.settings",
  unreachable: "par2.bucket.problem.unreachable",
  timeout: "par2.bucket.problem.timeout",
  network: "par2.bucket.problem.network",
  tls_untrusted: "par2.bucket.problem.tls_untrusted",
  tls_name: "par2.bucket.problem.tls_name",
  tls_expired: "par2.bucket.problem.tls_expired",
  tls: "par2.bucket.problem.tls",
  redirect: "par2.bucket.problem.redirect",
  region: "par2.bucket.problem.region",
  clock: "par2.bucket.problem.clock",
  credentials: "par2.bucket.problem.credentials",
  permission: "par2.bucket.problem.permission",
  no_bucket: "par2.bucket.problem.no_bucket",
  capacity: "par2.bucket.problem.capacity",
  throttled: "par2.bucket.problem.throttled",
  server: "par2.bucket.problem.server",
  unsupported: "par2.bucket.problem.unsupported",
  rejected: "par2.bucket.problem.rejected",
  missing: "par2.bucket.problem.missing",
  too_large: "par2.bucket.problem.too_large",
  mismatch: "par2.bucket.problem.mismatch",
  absence_unclear: "par2.bucket.problem.absence_unclear",
  ambiguous: "par2.bucket.problem.ambiguous",
} as const satisfies Record<Schemas["BucketProblem"], MessageKey>;

/** Pending uploads from the cached PAR2 overview, which the bucket status does not carry. */
const cachedPendingUploads = (client: QueryClient) =>
  client.getQueryData<Schemas["Par2Jobs"]>(["par2-jobs"])?.bucket?.pending_uploads ?? 0;

/** What is missing while the bucket experiment does not run: the experiment, or only the restart after turning it on. */
export function BucketExperimentHint() {
  const { t } = useTranslation();
  const view = useSettings().data;
  if (view?.settings.experiments.includes(BUCKET_EXPERIMENT)) return <p>{t("par2.bucket.detail.experiment_restart")}</p>;
  return (
    <p>
      <Trans
        i18nKey="par2.bucket.detail.experiment_required"
        components={{ settings_link: <Link className={inlineLink} to="/settings/experiments" /> }}
      />
    </p>
  );
}

/** Read access and counters from one shared cache entry. This requests no objects. */
export function useBucketStatus({ enabled = true }: { enabled?: boolean } = {}) {
  const client = useQueryClient();
  return useQuery({
    queryKey: bucketKey,
    queryFn: () => body(api.GET("/api/v1/health/par2/bucket")),
    enabled,
    refetchInterval: (q) => bucketPoll(q.state.data, cachedPendingUploads(client)),
  });
}

/** Pauses or resumes uploads, then redraws the status and the referenced storage. */
export function useBucketUploads() {
  const client = useQueryClient();
  const { t } = useTranslation();
  return useMutation({
    mutationFn: (enabled: boolean) => body(api.PUT("/api/v1/health/par2/bucket/uploads", { body: { enabled } })),
    onSuccess: (status, enabled) => {
      toast.success(enabled ? t("par2.bucket.toast.resumed") : t("par2.bucket.toast.paused"));
      // The reply is the state after the change; the refetch replaces any older read in flight.
      client.setQueryData(bucketKey, status);
      void client.invalidateQueries({ queryKey: bucketKey, exact: true });
      void client.invalidateQueries({ queryKey: ["par2-jobs"] });
    },
  });
}

/** The bucket's access as a `Status`, or nothing until it is known. */
export function BucketState({ status }: { status?: BucketStatus }) {
  const { t } = useTranslation();
  if (!status) return null;
  const a = access(status);
  // A state this UI does not know yet shows as the server names it.
  if (!Object.hasOwn(accessLabels, a)) {
    return (
      <Status tone="muted">
        <Trans i18nKey="par2.bucket.access.unknown" values={{ state: a }} components={english} />
      </Status>
    );
  }
  return <Status tone={accessTones[a]}>{t(accessLabels[a])}</Status>;
}

/** What the access state means, the pause or resume control, and errors of both. */
function BucketAccess({ status }: { status: UseQueryResult<BucketStatus> }) {
  const { t } = useTranslation();
  const uploads = useBucketUploads();
  const data = status.data;
  const a = data && access(data);
  const reason = data && problem(data);
  const known = reason != null && Object.hasOwn(problems, reason) ? reason : undefined;
  const detail = a != null && Object.hasOwn(accessDetails, a) ? (a as keyof typeof accessDetails) : undefined;
  // The server refuses to resume uploads while a detach brings repairs back to disk.
  const detaching = data?.detach?.state === "restoring";
  const action = detaching ? null : a === "uploading" ? false : a === "paused" ? true : null;
  // While a request runs, its label follows what was sent, not a state that changed since.
  const sent = uploads.isPending ? uploads.variables : action;
  // A failed pause or resume stays visible only while that is still the action on offer.
  const failed = uploads.isError && uploads.variables === action;
  return (
    <>
      <ReadFailure query={status} />
      {(a === "experiment_off" || detail || reason || detaching || (data?.connection.state === "off" && data.connection.bound)) && (
        <div className="text-muted-foreground space-y-1 text-xs">
          {reason && (
            <p className="break-words">
              {known ? (
                t(problems[known])
              ) : (
                <Trans i18nKey="par2.bucket.problem.unknown" values={{ problem: reason }} components={code} />
              )}
            </p>
          )}
          {a === "experiment_off" && <BucketExperimentHint />}
          {data?.connection.state === "off" && data.connection.bound && <p>{t("par2.bucket.detail.off")}</p>}
          {detaching ? <p>{t("par2.bucket.detail.detaching")}</p> : detail && <p>{t(accessDetails[detail])}</p>}
        </div>
      )}
      {sent != null && (
        <div>
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={uploads.isPending}
            onClick={() => action != null && uploads.mutate(action)}
          >
            {uploads.isPending ? <Loader2 className="animate-spin" /> : sent ? <Play /> : <Pause />}
            {uploads.isPending
              ? sent
                ? t("par2.bucket.resuming")
                : t("par2.bucket.pausing")
              : sent
                ? t("par2.bucket.resume")
                : t("par2.bucket.pause")}
          </Button>
        </div>
      )}
      {failed && <Failure error={uploads.error} />}
    </>
  );
}

/** "12 repaired articles are kept only in a bucket infinidysk cannot read now." */
export function BucketUnreadable({ bucket, status }: { bucket: Schemas["BucketStorage"]; status?: BucketStatus }) {
  const { t } = useTranslation();
  // Unknown access is not "cannot read": say nothing until the status arrives.
  if (!status || bucket.bucket_only_articles === 0 || (!status.read_problem && !unreadable(access(status)))) return null;
  return (
    <div className="text-xs">
      <Warning>{t("par2.bucket.unreadable", { count: bucket.bucket_only_articles })}</Warning>
    </div>
  );
}

/** Referenced storage and copy work of the repair bucket, from the local catalog. */
function BucketSummary({ bucket, status }: { bucket: Schemas["BucketStorage"]; status: UseQueryResult<BucketStatus> }) {
  const { t } = useTranslation();
  const stored = (objects: Schemas["StoredObjects"]) =>
    t("par2.bucket.stored", { count: objects.objects, size: bytes(objects.encoded_bytes) });
  return (
    <section aria-labelledby="par2-bucket" className="space-y-2 rounded-lg border px-3 py-2">
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
        <h3 id="par2-bucket" className="text-sm font-medium">
          {t("par2.bucket.title")}
        </h3>
        <span role="status" className="text-sm">
          <BucketState status={status.data} />
        </span>
      </div>
      <BucketUnreadable bucket={bucket} status={status.data} />
      <BucketAccess status={status} />
      <p className="text-muted-foreground text-xs">{t("par2.bucket.referenced")}</p>
      <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-xs">
        <dt className="text-muted-foreground">{t("par2.bucket.patches")}</dt>
        <dd className="tabular-nums">{stored(bucket.patches)}</dd>
        <dt className="text-muted-foreground">{t("par2.bucket.indexes")}</dt>
        <dd className="tabular-nums">{stored(bucket.indexes)}</dd>
        <dt className="text-muted-foreground">{t("par2.bucket.recovery")}</dt>
        <dd className="tabular-nums">{stored(bucket.recovery)}</dd>
        <dt className="text-muted-foreground">{t("par2.bucket.pending_uploads")}</dt>
        <dd className="tabular-nums">{num(bucket.pending_uploads)}</dd>
        <dt className="text-muted-foreground">{t("par2.bucket.failed_copies")}</dt>
        <dd className={bucket.failed_copies > 0 ? "text-warning-text tabular-nums" : "tabular-nums"}>{num(bucket.failed_copies)}</dd>
        <dt className="text-muted-foreground">{t("par2.bucket.bucket_only")}</dt>
        <dd className="tabular-nums">
          {t("par2.bucket.bucket_only_articles", {
            count: bucket.bucket_only_articles,
            from_sources: t("par2.bucket.from_sources", { count: bucket.bucket_only_sources }),
          })}
        </dd>
        {bucket.references_elsewhere > 0 && (
          <>
            <dt className="text-muted-foreground">{t("par2.bucket.elsewhere")}</dt>
            <dd className="tabular-nums">{t("par2.bucket.elsewhere_count", { count: bucket.references_elsewhere })}</dd>
          </>
        )}
        <dt className="text-muted-foreground">{t("par2.bucket.last_verified")}</dt>
        <dd title={bucket.last_verified_at != null ? stamp(bucket.last_verified_at) : undefined}>
          {bucket.last_verified_at != null ? ago(bucket.last_verified_at) : "–"}
        </dd>
      </dl>
    </section>
  );
}

/** Reach the switch even when its section is collapsed. */
function EnableHint({ className }: { className: string }) {
  return (
    <p className={className}>
      <Trans i18nKey="par2.enable_advanced" components={{ settings_link: <Link className={inlineLink} to="/settings/health#health-par2" /> }} />
    </p>
  );
}

export function Par2Actions({ id, hasNzb }: { id: string; hasNzb: boolean }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const status = useQuery({
    queryKey: ["par2", id],
    queryFn: () => body(api.GET("/api/v1/files/{id}/par2", { params: { path: { id } } })),
    refetchInterval: (q) =>
      refreshing(q.state.data) || pending(q.state.data?.verification) ? 2000 : false,
  });
  const act = useMutation({
    mutationFn: ({ verify, cancel = false }: { verify: boolean; cancel?: boolean }) => {
      const path = verify ? "/api/v1/files/{id}/verify" : "/api/v1/files/{id}/par2";
      return cancel
        ? body(api.DELETE(path, { params: { path: { id } } }))
        : body(api.POST(path, { params: { path: { id } } }));
    },
    onSuccess: (_, { cancel, verify }) => {
      toast.success(cancel ? t("par2.toast.cancel_requested") : verify ? t("par2.toast.check_queued") : t("par2.toast.repair_queued"));
      void client.invalidateQueries({ queryKey: ["par2", id] });
      void client.invalidateQueries({ queryKey: ["file", id] });
      void client.invalidateQueries({ queryKey: ["par2-jobs"] });
    },
    onError: (error) => toast.error(error.message),
  });
  if (status.isError && !status.data) return <Failure error={status.error} />;
  const enabled = status.data?.enabled ?? false;
  const jobs = [status.data?.repair, status.data?.verification].filter((job) => job != null);
  return (
    <section className="space-y-2" aria-label={t("par2.actions.label")}>
      <div className="flex flex-wrap gap-2">
        <ConfirmButton
          variant="outline"
          label={t("par2.actions.check")}
          title={t("par2.actions.check_title")}
          message={t("par2.actions.check_message")}
          confirm={t("par2.actions.check")}
          disabled={!enabled || act.isPending || pending(status.data?.verification)}
          onConfirm={() => act.mutate({ verify: true })}
        />
        <ConfirmButton
          variant="outline"
          label={t("par2.actions.repair")}
          title={t("par2.actions.repair_title")}
          message={t("par2.actions.repair_message")}
          confirm={t("par2.actions.repair")}
          disabled={!enabled || !hasNzb || act.isPending || refreshing(status.data)}
          onConfirm={() => act.mutate({ verify: false })}
        />
      </div>
      {act.isError && <Failure error={act.error} />}
      <NotRefreshed query={status} />
      {!enabled && <EnableHint className="text-muted-foreground text-xs" />}
      {!hasNzb && <p className="text-muted-foreground text-xs">{t("par2.actions.needs_nzb")}</p>}
      {/* A new state, step or reason is announced by itself, without the numbers around it. */}
      <div role="status" aria-atomic="false" className="space-y-3">
        {status.data?.refresh_pending && !status.data.repair && (
          <p className="text-muted-foreground text-xs">{t("par2.actions.refresh_pending")}</p>
        )}
        {jobs.map((job) => (
          <JobRow
            key={job.id}
            job={job}
            cancel={t("common.cancel")}
            busy={act.isPending}
            onCancel={() => act.mutate({ verify: job.verify_only, cancel: true })}
          />
        ))}
      </div>
      {status.data?.coverage && <Coverage coverage={status.data.coverage} hasRepairJob={!!status.data.repair} />}
    </section>
  );
}

/** "Availability for <file>: running", then the job's phase and reason. */
function JobAnnouncement({ job }: { job: Schemas["Par2Job"] }) {
  const { t } = useTranslation();
  const file = job.file_path ?? job.id;
  const { state } = job;
  let text;
  if (job.verify_only) {
    text = known(state) ? (
      t(verifyAnnouncement[state], { file })
    ) : (
      <Trans i18nKey="par2.announce.verify_unknown" values={{ file, state }} components={english} />
    );
  } else {
    text = known(state) ? (
      t(repairAnnouncement[state], { file })
    ) : (
      <Trans i18nKey="par2.announce.repair_unknown" values={{ file, state }} components={english} />
    );
  }
  return (
    <>
      <span className="block">{text}</span>
      <JobDetail job={job} className="block" />
    </>
  );
}

/** What an announcement compares first: a job's state or reason, not its phase or counters. */
const settled = (job: Schemas["Par2Job"]) => JSON.stringify([job.verify_only, job.state, job.reason ?? null]);

/**
 * The first listed job whose state or reason changed, for a polite live region. A phase-only change is announced
 * only when no job's state or reason changed, so a phase step never hides another job's failure.
 */
function useJobAnnouncement(jobs?: Schemas["Par2Job"][]) {
  const [seen, setSeen] = useState(jobs);
  const [changed, setChanged] = useState<Schemas["Par2Job"]>();
  if (jobs !== seen) {
    setSeen(jobs);
    const before = new Map(seen?.map((job) => [job.id, job]));
    const pairs = (jobs ?? []).flatMap((job) => {
      const old = before.get(job.id);
      return old ? [{ old, job }] : [];
    });
    const next =
      pairs.find(({ old, job }) => settled(old) !== settled(job)) ??
      pairs.find(({ old, job }) => (old.phase ?? null) !== (job.phase ?? null));
    if (next) setChanged(next.job);
  }
  return changed;
}

/** The PAR2 overview: jobs, repair storage and referenced bucket storage. Reads the catalog. */
export const par2Jobs = () => body(api.GET("/api/v1/health/par2"));

/**
 * The repair cleanup pause when it is resolved on the settings page `resolution` names. Shares the `par2-jobs`
 * query with Health; `live.ts`, the reconnect handler and the rollback and undo deletes refetch it.
 */
/**
 * The repair cleanup pause when `resolution` resolves it, and the read. A failed read must not look like "not paused",
 * and a pause kept from an earlier read may be stale, so callers show its `ReadFailure` beside it.
 */
export function useCleanupPause(resolution: Schemas["CleanupResolution"]) {
  const query = useQuery({ queryKey: ["par2-jobs"], queryFn: par2Jobs });
  const pause = query.data?.cleanup_pause;
  return { pause: pause?.resolution === resolution ? pause : undefined, query };
}

/** The file a job works on, above its folder, or the source set when no file is known. */
function JobFile({ job }: { job: Schemas["Par2Job"] }) {
  const { t } = useTranslation();
  const path = job.file_path ?? job.item_id;
  if (!path) return t("par2.jobs.source_set", { id: job.id });
  const at = path.lastIndexOf("/") + 1;
  return (
    <>
      {job.item_id ? (
        <Link className="font-medium hover:underline" to={`/explorer?item=${job.item_id}`}>
          {path.slice(at)}
        </Link>
      ) : (
        <span className="font-medium">{path.slice(at)}</span>
      )}
      {at > 1 && <span className="text-muted-foreground block text-xs">{path.slice(0, at)}</span>}
    </>
  );
}

export function Par2Jobs() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const query = useQuery({
    queryKey: ["par2-jobs"],
    queryFn: par2Jobs,
    // Poll only while there is work to watch. The count and the list are separate reads.
    // Uploads move without PAR2 repair, so they count even while it is off. Every render
    // reads this again, so a new bucket status starts or stops it.
    refetchInterval: (q) =>
      q.state.data?.enabled && (q.state.data.pending_jobs > 0 || q.state.data.jobs.some(watching))
        ? 5000
        : uploading(client.getQueryData<BucketStatus>(bucketKey), q.state.data?.bucket?.pending_uploads ?? 0)
          ? JOBS_UPLOADS_POLL_MS
          : false,
  });
  // Only a bound bucket or references to one have an access state worth showing.
  const bucketStatus = useBucketStatus({ enabled: query.data?.bucket != null });
  const failed = useReadFailed(query);
  const announcement = useJobAnnouncement(query.data?.jobs);
  const cancelJob = useMutation({
    mutationFn: (id: string) =>
      body(
        api.DELETE("/api/v1/health/par2-jobs/{id}", {
          params: { path: { id } },
        }),
      ),
    onSuccess: () => {
      toast.success(t("par2.toast.cancel_requested"));
      void client.invalidateQueries({ queryKey: ["par2-jobs"] });
      void client.invalidateQueries({ queryKey: ["par2"] });
    },
    onError: (error) => toast.error(error.message),
  });
  // A bucket shows its state, which comes after the jobs. Health hides what follows this until then.
  if (!query.isFetched || (query.data?.bucket && !bucketStatus.isFetched)) return <Loading />;
  // Under its own heading, so the error says which part of the page failed.
  if (!query.data)
    return (
      <section className="mb-6 space-y-3" aria-label={t("par2.jobs.label")}>
        <h2 className="font-medium">{t("par2.jobs.title")}</h2>
        {query.error ? <Failure error={query.error} /> : <Loading />}
      </section>
    );
  const { bucket, cleanup_pause, enabled, jobs, pending_jobs, storage_used_bytes } = query.data;
  if (!enabled && jobs.length === 0 && !cleanup_pause && !bucket && !failed) return null;
  return (
    <section className="mb-6 space-y-3" aria-label={t("par2.jobs.label")}>
      <h2 className="font-medium">{t("par2.jobs.title")}</h2>
      <NotRefreshed query={query} />
      <p className="text-muted-foreground text-sm">{t("par2.jobs.description")}</p>
      {!enabled && <EnableHint className="text-muted-foreground text-sm" />}
      <p role="status" className="text-muted-foreground text-sm">
        {storage_used_bytes == null
          ? t("par2.jobs.pending_no_storage", { count: pending_jobs })
          : t("par2.jobs.pending_storage", { count: pending_jobs, size: bytes(storage_used_bytes) })}
      </p>
      {cleanup_pause && <CleanupPaused pause={cleanup_pause} />}
      {bucket && <BucketSummary bucket={bucket} status={bucketStatus} />}
      <p role="status" className="sr-only">
        {announcement && <JobAnnouncement job={announcement} />}
      </p>
      {cancelJob.isError && <Failure error={cancelJob.error} />}

      {jobs.length > 0 && (
        <div className="divide-y rounded-lg border" aria-label={t("par2.jobs.list_label")}>
          <p className="px-3 py-2 text-sm font-medium">{t("par2.jobs.list_title")}</p>
          {jobs.map((job) => (
            <div key={job.id} className="px-3 py-2.5">
              <JobRow job={job} name={<JobFile job={job} />} cancel={t("par2.jobs.cancel")} busy={cancelJob.isPending} onCancel={() => cancelJob.mutate(job.id)} />
            </div>
          ))}
        </div>
      )}
    </section>
  );
}
