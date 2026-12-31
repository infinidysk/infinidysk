import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { CircleAlert, CircleArrowUp, Loader2, TriangleAlert } from "lucide-react";
import { type RefObject, useEffect, useRef, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { toast } from "sonner";
import { api, body, HttpError, type Schemas } from "./api/client";
import { ago, bytes, stamp } from "./format";
import type { MessageKey } from "./i18n";
import { waitForRestart } from "./settings";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { useOutdated } from "./connection";
import { Failure, InfoTip, NotRefreshed } from "./ui";

type View = Schemas["UpdateView"];
type Job = Schemas["UpdateJob"];

/** A new version that hangs is given 10 minutes before the previous one comes back. */
const RESTART_WAIT_MS = 15 * 60_000;
/** The time of the newest problem this browser dismissed. */
const SEEN = "infinidysk.update-seen";

/** The version of a release tag: `v2.1.0` is `2.1.0`. */
const release = (tag: string) => tag.replace(/^v/, "");

/** How this install is updated, the release on offer and the update in progress. */
export function useUpdate() {
  return useQuery({
    queryKey: ["update"],
    queryFn: () => body(api.GET("/api/v1/update")),
    // Every second while a download or a restart runs.
    refetchInterval: (query) => {
      const step = query.state.data?.job?.step;
      return step && step !== "ready" ? 1000 : 60_000;
    },
  });
}

const methods: Record<Schemas["UpdateMethod"], MessageKey> = {
  in_app: "update.method.in_app",
  container: "update.method.container",
  package: "update.method.package",
  manual: "update.method.manual",
};

/** The line of the version card that says how this install gets a newer version. */
export function UpdateMethod() {
  const { t } = useTranslation();
  const view = useUpdate().data;
  if (!view) return null;
  return (
    <span className="flex items-center gap-1.5">
      <span className="text-muted-foreground">{t("update.method.label")}</span>
      <Badge variant="outline">{t(methods[view.method])}</Badge>
      <InfoTip label={t("update.method.about")}>
        {view.advice ? <span lang="en">{view.advice}</span> : t("update.method.advice")}
      </InfoTip>
    </span>
  );
}

const reasons: Record<Schemas["UpdateFailure"], MessageKey> = {
  no_network: "update.reason.no_network",
  not_published: "update.reason.not_published",
  rate_limited: "update.reason.rate_limited",
  too_large: "update.reason.too_large",
  bad_signature: "update.reason.bad_signature",
  unknown_key: "update.reason.unknown_key",
  wrong_release: "update.reason.wrong_release",
  bad_archive: "update.reason.bad_archive",
  does_not_run: "update.reason.does_not_run",
  not_writable: "update.reason.not_writable",
  no_space: "update.reason.no_space",
  no_way_back: "update.reason.no_way_back",
  interrupted: "update.reason.interrupted",
  swap_failed: "update.reason.swap_failed",
  start_failed: "update.reason.start_failed",
  start_timeout: "update.reason.start_timeout",
};

/** A download that failed in this process, else the last update that did not hold. */
function problemOf(view: View) {
  if (view.failure) {
    const { version, reason, detail, at_ms } = view.failure;
    return { failed: "download" as const, version: release(version), reason, detail, at: at_ms };
  }
  if (view.last && view.last.outcome !== "updated") {
    const { to, reason, detail, at_ms } = view.last;
    return { failed: "install" as const, version: to, reason, detail, at: at_ms };
  }
  return null;
}

/** The install was accepted, but the new version has not answered: installing again cannot help. */
class NotBack extends Error {}

/**
 * Whether the server took an install whose answer was lost. It marks the job `restarting` before it
 * answers, so a process that still runs tells; one that does not answer is most likely stopping.
 */
async function installTaken(before: number, version: string): Promise<boolean> {
  try {
    if ((await body(api.GET("/api/v1/status"))).started_ms !== before) return true;
    const job = (await body(api.GET("/api/v1/update"))).job;
    return job?.version === version && job.step === "restarting";
  } catch {
    return true;
  }
}

/** System page notice: the release on offer, its download and install, and how the last update ended. */
export function UpdateNotice() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const update = useUpdate();
  const view = update.data;
  const [seen, setSeen] = useState(() => Number(localStorage.getItem(SEEN)) || 0);
  // The download the dialog asks about. Kept after the restart clears `job`, so an error still names it.
  const [target, setTarget] = useState<Job | null>(null);
  const [open, setOpen] = useState(false);
  // Radix has no trigger to give focus back to, because the dialog may also open by itself.
  const installButton = useRef<HTMLButtonElement>(null);
  const ask = (ready: Job) => {
    setTarget(ready);
    setOpen(true);
  };
  const download = useMutation({
    mutationFn: (version: string) => body(api.POST("/api/v1/update", { body: { version } })),
    onSuccess: (next) => client.setQueryData(["update"], next),
  });
  const install = useMutation({
    mutationFn: async (version: string) => {
      const before = (await body(api.GET("/api/v1/status"))).started_ms;
      try {
        await body(api.POST("/api/v1/update/install", { body: { version } }));
      } catch (error) {
        // A refusal from infinidysk is final; a lost answer or a proxy error may hide an install that started.
        if (error instanceof HttpError && error.status < 500) throw error;
        if (!(await installTaken(before, version))) {
          throw new Error(t("update.install.unreachable"));
        }
      }
      let outcome;
      try {
        outcome = await waitForRestart(before, { deadlineMs: RESTART_WAIT_MS });
      } catch {
        throw new NotBack(t("update.install.not_back"));
      }
      if (outcome === "signed-out") {
        window.location.reload();
        return null;
      }
      // The new process answered; a failed read here is refetched below and is not an install error.
      return body(api.GET("/api/v1/update")).catch(() => null);
    },
    onSuccess: (next, version) => {
      setOpen(false);
      if (next) client.setQueryData(["update"], next);
      if (next?.last?.outcome === "updated" && release(next.last.to) === release(version)) toast.success(t("update.install.done", { version: release(version) }));
      void client.invalidateQueries();
    },
  });
  // Asks to install when a download this tab watched gets ready.
  const current = view?.job ?? null;
  const busy = install.isPending || install.isError;
  const was = useRef(current?.step);
  useEffect(() => {
    const step = current?.step;
    if (current && step === "ready" && was.current && was.current !== "ready") ask(current);
    // Another tab installed or replaced the download: the dialog must not come back later for the old one.
    else if (!busy && step !== "ready") setOpen(false);
    else if (!busy && current && (current.version !== target?.version || current.schema_changed !== target.schema_changed)) setTarget(current);
    was.current = step;
  }, [current, busy, target]);

  if (!view) return null;
  const { offered, job } = view;
  const can = !view.reason;
  const problem = problemOf(view);
  const retry = offered && can ? () => download.mutate(offered.version) : undefined;
  const dialog =
    target && (job?.step === "ready" || install.isPending || install.isError) ? (
      <InstallDialog
        job={target}
        open={open}
        pending={install.isPending}
        error={install.error}
        onOpenChange={(next) => {
          if (install.isPending) return;
          setOpen(next);
          if (!next) install.reset();
        }}
        onInstall={() => install.mutate(target.version)}
        returnFocus={installButton}
      />
    ) : null;

  if (problem && problem.at > seen && !job && !install.isPending) {
    // A reason a later version writes still gets a sentence.
    const reason = problem.reason && Object.hasOwn(reasons, problem.reason) ? reasons[problem.reason as Schemas["UpdateFailure"]] : undefined;
    const dismiss = () => {
      localStorage.setItem(SEEN, String(problem.at));
      setSeen(problem.at);
      download.reset();
    };
    return (
      <>
        <Alert variant="destructive" className="mb-6">
          <CircleAlert />
          <AlertTitle>
            {problem.failed === "download"
              ? t("update.problem.download", { version: problem.version })
              : t("update.problem.install", { version: problem.version })}
          </AlertTitle>
          <AlertDescription>
            <p>
              {reason ? t(reason) : t("update.problem.unknown")}
              {problem.detail && (
                <span lang="en" className="mt-1 block font-mono text-xs break-words">
                  {problem.detail}
                </span>
              )}
            </p>
            <div className="flex flex-wrap gap-2">
              {retry && (
                <Button size="sm" variant="outline" disabled={download.isPending} onClick={retry}>
                  {download.isPending && <Loader2 className="animate-spin" />}
                  {t("update.problem.retry")}
                </Button>
              )}
              <Button size="sm" variant="ghost" onClick={dismiss}>
                {t("update.problem.dismiss")}
              </Button>
            </div>
            {download.isError && (
              <p role="alert" className="mt-2">
                <span lang="en">{download.error.message}</span>
              </p>
            )}
          </AlertDescription>
        </Alert>
        {dialog}
      </>
    );
  }
  if (!offered && !job) return dialog;

  const version = release(job?.version ?? offered!.version);
  const restarting = install.isPending || job?.step === "restarting";
  const viewRelease = offered && (
    <a href={offered.url} target="_blank" rel="noreferrer">
      {t("update.offer.view_release")}
    </a>
  );
  return (
    <>
      <Alert className="mb-6">
        <CircleArrowUp />
        <AlertTitle>{t("update.offer.title", { version })}</AlertTitle>
        <AlertDescription>
          <NotRefreshed query={update} className="text-foreground" />
          {!can && !job ? (
            <>
              <p lang="en">{view.advice}</p>
              {viewRelease}
            </>
          ) : restarting ? (
            <p className="flex items-center gap-2">
              <Loader2 className="size-4 shrink-0 animate-spin" />
              {t("update.offer.restarting")}
            </p>
          ) : job && job.step !== "ready" ? (
            <Progress job={job} />
          ) : job ? (
            <>
              <p>{t("update.offer.ready", { version })}</p>
              <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
                <Button ref={installButton} size="sm" variant="outline" onClick={() => ask(job)}>
                  {t("update.offer.install")}
                </Button>
                {viewRelease}
              </div>
            </>
          ) : (
            <>
              <p>{t("update.offer.idle")}</p>
              <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
                <Button size="sm" variant="outline" disabled={download.isPending} onClick={retry}>
                  {download.isPending && <Loader2 className="animate-spin" />}
                  {t("update.offer.update")}
                </Button>
                {viewRelease}
              </div>
              {download.isError && (
                <p role="alert" className="text-destructive mt-2">
                  <span lang="en">{download.error.message}</span>
                </p>
              )}
            </>
          )}
        </AlertDescription>
      </Alert>
      {dialog}
    </>
  );
}

/** The name of the progress bar for each step. */
const steps: Record<Job["step"], MessageKey> = {
  downloading: "update.step.downloading",
  verifying: "update.step.verifying",
  checking: "update.step.checking",
  ready: "update.step.ready",
  restarting: "update.step.restarting",
};

function Progress({ job }: { job: Job }) {
  const { t } = useTranslation();
  const downloading = job.step === "downloading";
  const percent = downloading && job.total_bytes ? Math.min(100, Math.round((job.done_bytes / job.total_bytes) * 100)) : undefined;
  const label = !downloading
    ? job.step === "verifying"
      ? t("update.progress.verifying")
      : t("update.progress.checking")
    : job.total_bytes
      ? t("update.progress.downloading_of", { done: bytes(job.done_bytes), total: bytes(job.total_bytes) })
      : t("update.progress.downloading", { done: bytes(job.done_bytes) });
  return (
    <div className="space-y-1.5">
      <p className="tabular-nums">{label}</p>
      <div
        className="bg-muted h-1.5 overflow-hidden rounded-full"
        role="progressbar"
        aria-label={t(steps[job.step], { version: release(job.version) })}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={percent}
      >
        <div
          className={percent === undefined ? "bg-primary/40 h-full w-1/3 motion-safe:animate-pulse" : "bg-primary h-full transition-[width]"}
          style={percent === undefined ? undefined : { width: `${percent}%` }}
        />
      </div>
    </div>
  );
}

function InstallDialog({
  job,
  open,
  pending,
  error,
  onOpenChange,
  onInstall,
  returnFocus,
}: {
  job: Job;
  open: boolean;
  pending: boolean;
  error: Error | null;
  onOpenChange: (open: boolean) => void;
  onInstall: () => void;
  returnFocus: RefObject<HTMLButtonElement | null>;
}) {
  const { t } = useTranslation();
  const version = release(job.version);
  // Kept fresh by the `live` server-sent event.
  const live = useQuery({ queryKey: ["live"], queryFn: () => body(api.GET("/api/v1/live")), staleTime: Infinity }).data;
  const current = useQuery({ queryKey: ["status"], queryFn: () => body(api.GET("/api/v1/status")) }).data?.version;
  const update = useUpdate();
  const view = update.data;
  const outdated = useOutdated();
  // Only a schema change needs to know where the backup comes from.
  const database = useQuery({
    queryKey: ["database"],
    queryFn: () => body(api.GET("/api/v1/database")),
    enabled: open && Boolean(job.schema_changed),
  }).data;
  const reads = live?.reads.length ?? 0;
  const imports = live?.imports.length ?? 0;
  const backup = view?.newest_backup_ms;
  const notBack = error instanceof NotBack;
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        className="sm:max-w-md"
        showCloseButton={!pending}
        onCloseAutoFocus={(event) => {
          if (!returnFocus.current) return;
          event.preventDefault();
          returnFocus.current.focus();
        }}
      >
        <DialogHeader>
          <DialogTitle>{t("update.dialog.title", { version })}</DialogTitle>
          <DialogDescription>
            {t("update.dialog.restart")}{" "}
            {!live || outdated
              ? t("update.dialog.activity_unknown")
              : reads + imports === 0
                ? t("update.dialog.idle")
                : [
                    reads > 0 && t("update.dialog.streams", { count: reads }),
                    imports > 0 && t("update.dialog.imports", { count: imports }),
                  ]
                    .filter(Boolean)
                    .join(" ")}
          </DialogDescription>
        </DialogHeader>
        <NotRefreshed query={update} modal />
        {job.schema_changed ? (
          <Alert>
            <TriangleAlert className="text-warning-text" />
            <AlertTitle>{t("update.dialog.schema_title", { version })}</AlertTitle>
            <AlertDescription>
              <p>{t("update.dialog.schema")}</p>
              {database?.backend === "postgres" ? (
                <p>{t("update.dialog.dump")}</p>
              ) : database ? (
                <p>
                  {backup ? (
                    <Trans
                      i18nKey="update.dialog.backup"
                      values={{ time: ago(backup) }}
                      components={{ time: <span title={stamp(backup)} /> }}
                    />
                  ) : (
                    t("update.dialog.no_backup")
                  )}
                  {!pending && (
                    <>
                      {" "}
                      <Link to="/settings/backups">{t("update.dialog.open_backups")}</Link>
                    </>
                  )}
                </p>
              ) : null}
            </AlertDescription>
          </Alert>
        ) : (
          <p className="text-muted-foreground text-sm">
            {current ? t("update.dialog.rollback", { version, current }) : t("update.dialog.rollback_previous", { version })}
          </p>
        )}
        {error && <Failure error={error} />}
        <DialogFooter>
          <Button type="button" variant="outline" disabled={pending} onClick={() => onOpenChange(false)}>
            {notBack ? t("common.close") : t("common.cancel")}
          </Button>
          {notBack ? (
            <Button type="button" onClick={() => window.location.reload()}>
              {t("update.dialog.reload")}
            </Button>
          ) : (
            <Button type="button" disabled={pending} onClick={onInstall}>
              {pending ? (
                <>
                  <Loader2 className="animate-spin" /> {t("update.dialog.restarting")}
                </>
              ) : (
                t("update.dialog.install")
              )}
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
