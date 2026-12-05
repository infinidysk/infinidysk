import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { TFunction } from "i18next";
import { useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { toast } from "sonner";
import { api, body, type Schemas } from "./api/client";
import { bytes, duration, stamp } from "./format";
import type { MessageKey } from "./i18n";
import { Button } from "@/components/ui/button";
import { ConfirmButton, Failure, Loading } from "./ui";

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

/** What each state is called in a status line. */
const stateNames: Record<Par2StateName, MessageKey> = {
  queued: "par2.state.queued",
  running: "par2.state.running",
  available: "par2.state.available",
  verified: "par2.state.verified",
  repaired: "par2.state.repaired",
  deferred: "par2.state.deferred",
  damaged: "par2.state.damaged",
  unavailable: "par2.state.unavailable",
  failed: "par2.state.failed",
  cancelled: "par2.state.cancelled",
};

/** The name of a state; one the UI does not know yet shows as the server sends it. */
const stateName = (t: TFunction, state: string) =>
  Object.hasOwn(stateNames, state) ? t(stateNames[state as Par2StateName]) : state;

/** "Availability: running — reason", with the server's reason marked as English. */
function JobStatusText({ job }: { job: Schemas["Par2Job"] }) {
  const { t } = useTranslation();
  const state = stateName(t, job.state);
  const reason = { reason: <span lang="en" /> };
  if (job.verify_only) {
    return job.reason ? (
      <Trans i18nKey="par2.status.verify_reason" values={{ state, reason: job.reason }} components={reason} />
    ) : (
      t("par2.status.verify", { state })
    );
  }
  return job.reason ? (
    <Trans i18nKey="par2.status.repair_reason" values={{ state, reason: job.reason }} components={reason} />
  ) : (
    t("par2.status.repair", { state })
  );
}

const PENDING: readonly string[] = [Par2State.Queued, Par2State.Running, Par2State.Deferred];

const pending = (job?: Schemas["Par2Job"] | null) => !!job && PENDING.includes(job.state);

function JobProgress({ job }: { job: Schemas["Par2Job"] }) {
  const { t } = useTranslation();
  const transferred = bytes(job.transferred_bytes);
  return (
    <>
      {job.transferred_bytes > 0 && (
        <span>
          {job.verify_only
            ? t("par2.progress.read_for_checks", { size: transferred })
            : t("par2.progress.from_providers", { size: transferred })}
        </span>
      )}
      {job.verify_only && job.total_articles > 0 && (
        <span>{t("par2.progress.articles_checked", { count: job.total_articles, checked: job.checked_articles })}</span>
      )}
      {!job.verify_only && job.completed_requests > 0 && (
        <span>
          {t("par2.progress.provider_reads", { count: job.completed_requests })} ·{" "}
          {t("par2.progress.missing", { count: job.missing_requests })}
        </span>
      )}
      {job.stored_bytes > 0 && <span>{t("par2.progress.saved", { size: bytes(job.stored_bytes) })}</span>}
      {job.verified_bytes > 0 && <span>{t("par2.progress.verified", { size: bytes(job.verified_bytes) })}</span>}
      {job.duration_ms > 0 && <span>{duration(Math.ceil(job.duration_ms / 1000))}</span>}
      <span>{t("par2.progress.attempts", { attempts: job.attempts })}</span>
      {job.state === Par2State.Deferred && <span>{t("par2.progress.retry_after", { time: stamp(job.next_at) })}</span>}
    </>
  );
}

/** "Enable PAR2 repair in Settings → Experiments and restart first." */
function EnableHint({ className }: { className: string }) {
  return (
    <p className={className}>
      <Trans i18nKey="par2.enable_hint" components={{ link: <Link className="underline" to="/settings/experiments" /> }} />
    </p>
  );
}

export function Par2Actions({ id, hasNzb }: { id: string; hasNzb: boolean }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const status = useQuery({
    queryKey: ["par2", id],
    queryFn: () => body(api.GET("/api/v1/files/{id}/par2", { params: { path: { id } } })),
    refetchInterval: (q) => (pending(q.state.data?.repair) || pending(q.state.data?.verification) ? 2000 : false),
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
  if (status.isError) return <Failure error={status.error} />;
  const enabled = status.data?.enabled ?? false;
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
          disabled={!enabled || !hasNzb || act.isPending || pending(status.data?.repair)}
          onConfirm={() => act.mutate({ verify: false })}
        />
      </div>
      {act.isError && <Failure error={act.error} />}
      {!enabled && <EnableHint className="text-muted-foreground text-xs" />}
      {!hasNzb && <p className="text-muted-foreground text-xs">{t("par2.actions.needs_nzb")}</p>}
      <div role="status" className="text-muted-foreground space-y-1 text-xs">
        {([false, true] as const).map((verify) => {
          const job = verify ? status.data?.verification : status.data?.repair;
          return (
            job && (
              <div key={String(verify)} className="flex flex-wrap items-center gap-2">
                <span>
                  <JobStatusText job={job} />
                </span>
                <JobProgress job={job} />
                {pending(job) && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    disabled={act.isPending}
                    onClick={() => act.mutate({ verify, cancel: true })}
                  >
                    {t("common.cancel")}
                  </Button>
                )}
              </div>
            )
          );
        })}
      </div>
    </section>
  );
}

function describe(t: TFunction, job: Schemas["Par2Job"]) {
  const values = { file: job.file_path ?? job.id, state: stateName(t, job.state) };
  const reason = job.reason;
  if (job.verify_only) {
    return reason ? t("par2.announce.verify_reason", { ...values, reason }) : t("par2.announce.verify", values);
  }
  return reason ? t("par2.announce.repair_reason", { ...values, reason }) : t("par2.announce.repair", values);
}

/** The latest change of a listed job's state or reason, for a polite live region. */
function useJobAnnouncement(jobs?: Schemas["Par2Job"][]) {
  const { t } = useTranslation();
  const [seen, setSeen] = useState(jobs);
  const [announcement, setAnnouncement] = useState("");
  if (jobs !== seen) {
    setSeen(jobs);
    const before = new Map(seen?.map((job) => [job.id, describe(t, job)]));
    const changed = jobs?.find((job) => before.has(job.id) && before.get(job.id) !== describe(t, job));
    if (changed) setAnnouncement(describe(t, changed));
  }
  return announcement;
}

export function Par2Jobs() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const query = useQuery({
    queryKey: ["par2-jobs"],
    queryFn: () => body(api.GET("/api/v1/health/par2")),
    // Poll only while there is work to watch. The count and the list are separate reads.
    refetchInterval: (q) =>
      q.state.data?.enabled && (q.state.data.pending_jobs > 0 || q.state.data.jobs.some(pending))
        ? 5000
        : false,
  });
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
  if (query.isPending) return <Loading />;
  if (query.isError) return <Failure error={query.error} />;
  const { enabled, jobs, pending_jobs, storage_used_bytes } = query.data;
  if (!enabled && jobs.length === 0) return null;
  return (
    <section className="mb-6 space-y-3" aria-label={t("par2.jobs.label")}>
      <h2 className="font-medium">{t("par2.jobs.title")}</h2>
      <p className="text-muted-foreground text-sm">{t("par2.jobs.description")}</p>
      {!enabled && <EnableHint className="text-muted-foreground text-sm" />}
      <p role="status" className="text-muted-foreground text-sm">
        {storage_used_bytes == null
          ? t("par2.jobs.pending_no_storage", { count: pending_jobs })
          : t("par2.jobs.pending_storage", { count: pending_jobs, size: bytes(storage_used_bytes) })}
      </p>
      <p role="status" className="sr-only">
        {announcement}
      </p>
      {cancelJob.isError && <Failure error={cancelJob.error} />}

      {jobs.length > 0 && (
        <div className="divide-y rounded-lg border" aria-label={t("par2.jobs.list_label")}>
          <p className="px-3 py-2 text-sm font-medium">{t("par2.jobs.list_title")}</p>
          {jobs.map((job) => (
            <div key={job.id} className="space-y-1 px-3 py-2 text-xs">
              <div className="flex flex-wrap items-center gap-2">
                {job.item_id ? (
                  <Link className="min-w-0 break-all underline" to={`/explorer?item=${job.item_id}`}>
                    {job.file_path ?? job.item_id}
                  </Link>
                ) : (
                  <span className="min-w-0 break-all">{job.file_path ?? t("par2.jobs.source_set", { id: job.id })}</span>
                )}
                <span>
                  {job.verify_only
                    ? t("par2.status.verify", { state: stateName(t, job.state) })
                    : t("par2.status.repair", { state: stateName(t, job.state) })}
                </span>
                {pending(job) && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    disabled={cancelJob.isPending}
                    onClick={() => cancelJob.mutate(job.id)}
                  >
                    {t("par2.jobs.cancel")}
                  </Button>
                )}
              </div>
              {job.state === Par2State.Running && (
                <progress
                  className="h-1 w-full accent-primary"
                  aria-label={t("par2.jobs.current")}
                  max={job.verify_only && job.total_articles > 0 ? job.total_articles : undefined}
                  value={job.verify_only && job.total_articles > 0 ? job.checked_articles : undefined}
                />
              )}
              {job.reason && (
                <p lang="en" className="break-words text-muted-foreground">
                  {job.reason}
                </p>
              )}
              <div className="text-muted-foreground flex flex-wrap gap-x-3 gap-y-1">
                <JobProgress job={job} />
              </div>
            </div>
          ))}
        </div>
      )}
    </section>
  );
}
