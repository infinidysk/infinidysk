import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { CircleAlert, CircleArrowUp, Loader2, TriangleAlert } from "lucide-react";
import { type RefObject, useEffect, useRef, useState } from "react";
import { Link } from "react-router";
import { toast } from "sonner";
import { api, body, HttpError, type Schemas } from "./api/client";
import { ago, bytes, num, stamp } from "./format";
import { waitForRestart } from "./settings";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Failure, InfoTip } from "./ui";

type View = Schemas["UpdateView"];
type Job = Schemas["UpdateJob"];

/** A new version that hangs is given 10 minutes before the previous one comes back. */
const RESTART_WAIT_MS = 15 * 60_000;
/** The time of the newest problem this browser dismissed. */
const SEEN = "infinidysk.update-seen";

/** The version of a release tag: `v2.1.0` is `2.1.0`. */
const release = (tag: string) => tag.replace(/^v/, "");

const plural = (n: number, one: string) => `${num(n)} ${one}${n === 1 ? "" : "s"}`;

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

const methods: Record<Schemas["UpdateMethod"], string> = {
  in_app: "In-app",
  container: "Container image",
  package: "Package manager",
  manual: "By hand",
};

/** The line of the version card that says how this install gets a newer version. */
export function UpdateMethod() {
  const view = useUpdate().data;
  if (!view) return null;
  return (
    <span className="flex items-center gap-1.5">
      <span className="text-muted-foreground">Updates</span>
      <Badge variant="outline">{methods[view.method]}</Badge>
      <InfoTip label="About updates">
        {view.advice ?? "When a new release is out, this page offers to download and install it."}
      </InfoTip>
    </span>
  );
}

const reasons: Record<Schemas["UpdateFailure"], string> = {
  no_network: "The download server could not be reached. Check the internet connection, then try again.",
  not_published: "This release has no download for this system yet. Try again later, or update by hand.",
  rate_limited: "The download server asked to slow down. Try again later.",
  too_large: "The download is larger than a release can be, so it was stopped. Update by hand.",
  bad_signature: "The download does not match its signature, so it was removed. Try again; if this repeats, update by hand.",
  unknown_key: "This release is signed with a key this version does not know. Update by hand once.",
  wrong_release: "The signature belongs to another release, so the download was removed. Try again later.",
  bad_archive: "The download is not a release infinidysk can install, so it was removed. Update by hand.",
  does_not_run: "The new version does not run on this system. Nothing changed.",
  not_writable: "infinidysk cannot write to its install folder. Give the folder to the user that runs infinidysk, or update by hand.",
  no_space: "There is not enough free disk space for the download. Free some space, then try again.",
  no_way_back: "The new version did not start after it changed the database. The logs give the steps to go back.",
  interrupted: "infinidysk stopped before the new version was installed. Nothing changed.",
  swap_failed: "The files could not be replaced. The previous version is still installed.",
  start_failed: "The new version did not start. The previous version is running again.",
  start_timeout: "The new version was not ready in time, so infinidysk went back to the previous version.",
};

/** A download that failed in this process, else the last update that did not hold. */
function problemOf(view: View) {
  if (view.failure) {
    const { version, reason, detail, at_ms } = view.failure;
    return { title: `${release(version)} could not be downloaded`, reason, detail, at: at_ms };
  }
  if (view.last && view.last.outcome !== "updated") {
    const { to, reason, detail, at_ms } = view.last;
    return { title: `${to} was not installed`, reason, detail, at: at_ms };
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
  const client = useQueryClient();
  const view = useUpdate().data;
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
          throw new Error("The install request did not reach infinidysk, so nothing changed. Check the connection, then try again.");
        }
      }
      let outcome;
      try {
        outcome = await waitForRestart(before, { deadlineMs: RESTART_WAIT_MS });
      } catch {
        throw new NotBack("infinidysk has not come back after 15 minutes; check its logs");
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
      if (next?.last?.outcome === "updated" && release(next.last.to) === release(version)) toast.success(`Updated to ${release(version)}`);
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
    const dismiss = () => {
      localStorage.setItem(SEEN, String(problem.at));
      setSeen(problem.at);
      download.reset();
    };
    return (
      <>
        <Alert variant="destructive" className="mb-6">
          <CircleAlert />
          <AlertTitle>{problem.title}</AlertTitle>
          <AlertDescription>
            <p>
              {reasons[problem.reason as Schemas["UpdateFailure"]] ?? "The update did not finish."}
              {problem.detail && <span className="mt-1 block font-mono text-xs break-words">{problem.detail}</span>}
            </p>
            <div className="flex flex-wrap gap-2">
              {retry && (
                <Button size="sm" variant="outline" disabled={download.isPending} onClick={retry}>
                  {download.isPending && <Loader2 className="animate-spin" />}
                  Try again
                </Button>
              )}
              <Button size="sm" variant="ghost" onClick={dismiss}>
                Dismiss
              </Button>
            </div>
            {download.isError && (
              <p role="alert" className="mt-2">
                {download.error.message}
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
      View release
    </a>
  );
  return (
    <>
      <Alert className="mb-6">
        <CircleArrowUp />
        <AlertTitle>infinidysk {version} is available</AlertTitle>
        <AlertDescription>
          {!can && !job ? (
            <>
              <p>{view.advice}</p>
              {viewRelease}
            </>
          ) : restarting ? (
            <p className="flex items-center gap-2">
              <Loader2 className="size-4 shrink-0 animate-spin" />
              Waiting for infinidysk to restart.
            </p>
          ) : job && job.step !== "ready" ? (
            <Progress job={job} />
          ) : job ? (
            <>
              <p>{version} is downloaded and checked. Installing it restarts infinidysk.</p>
              <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
                <Button ref={installButton} size="sm" variant="outline" onClick={() => ask(job)}>
                  Install
                </Button>
                {viewRelease}
              </div>
            </>
          ) : (
            <>
              <p>The download interrupts nothing. infinidysk asks before it restarts.</p>
              <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
                <Button size="sm" variant="outline" disabled={download.isPending} onClick={retry}>
                  {download.isPending && <Loader2 className="animate-spin" />}
                  Update
                </Button>
                {viewRelease}
              </div>
              {download.isError && (
                <p role="alert" className="text-destructive mt-2">
                  {download.error.message}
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

const steps: Record<Job["step"], string> = {
  downloading: "Downloading",
  verifying: "Verifying",
  checking: "Checking",
  ready: "Downloaded",
  restarting: "Installing",
};

function Progress({ job }: { job: Job }) {
  const downloading = job.step === "downloading";
  const percent = downloading && job.total_bytes ? Math.min(100, Math.round((job.done_bytes / job.total_bytes) * 100)) : undefined;
  const label = !downloading
    ? job.step === "verifying"
      ? "Verifying the signature…"
      : "Checking that the new version runs on this system…"
    : job.total_bytes
      ? `Downloading ${bytes(job.done_bytes)} of ${bytes(job.total_bytes)}`
      : `Downloading ${bytes(job.done_bytes)}`;
  return (
    <div className="space-y-1.5">
      <p className="tabular-nums">{label}</p>
      <div
        className="bg-muted h-1.5 overflow-hidden rounded-full"
        role="progressbar"
        aria-label={`${steps[job.step]} ${release(job.version)}`}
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
  const version = release(job.version);
  // Kept fresh by the `live` server-sent event.
  const live = useQuery({ queryKey: ["live"], queryFn: () => body(api.GET("/api/v1/live")), staleTime: Infinity }).data;
  const current = useQuery({ queryKey: ["status"], queryFn: () => body(api.GET("/api/v1/status")) }).data?.version;
  const view = useUpdate().data;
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
          <DialogTitle>Install {version} and restart?</DialogTitle>
          <DialogDescription>
            The restart takes a few seconds, and the mount is unavailable until infinidysk is back.{" "}
            {!live
              ? "What is streaming or importing right now is not known yet; open streams will stop."
              : reads + imports === 0
                ? "Nothing is streaming or importing right now."
                : [
                    reads > 0 && `${plural(reads, "open stream")} will stop; press play again afterwards.`,
                    imports > 0 && `${plural(imports, "import")} will continue after the restart.`,
                  ]
                    .filter(Boolean)
                    .join(" ")}
          </DialogDescription>
        </DialogHeader>
        {job.schema_changed ? (
          <Alert>
            <TriangleAlert className="text-warning-text" />
            <AlertTitle>{version} changes the database</AlertTitle>
            <AlertDescription>
              <p>
                If it does not start, infinidysk cannot go back by itself. To go back you need a backup made before this update.
              </p>
              {database?.backend === "postgres" ? (
                <p>Take a database dump first.</p>
              ) : database ? (
                <p>
                  {backup ? (
                    <>
                      Your newest scheduled or manual backup is from <span title={stamp(backup)}>{ago(backup)}</span>.
                    </>
                  ) : (
                    "No scheduled or manual backup was found."
                  )}
                  {!pending && (
                    <>
                      {" "}
                      <Link to="/settings/backups">Open backups</Link>
                    </>
                  )}
                </p>
              ) : null}
            </AlertDescription>
          </Alert>
        ) : (
          <p className="text-muted-foreground text-sm">
            If {version} does not start, infinidysk goes back to {current ?? "the previous version"} by itself.
          </p>
        )}
        {error && <Failure error={error} />}
        <DialogFooter>
          <Button type="button" variant="outline" disabled={pending} onClick={() => onOpenChange(false)}>
            {notBack ? "Close" : "Cancel"}
          </Button>
          {notBack ? (
            <Button type="button" onClick={() => window.location.reload()}>
              Reload page
            </Button>
          ) : (
            <Button type="button" disabled={pending} onClick={onInstall}>
              {pending ? (
                <>
                  <Loader2 className="animate-spin" /> Restarting…
                </>
              ) : (
                "Install and restart"
              )}
            </Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
