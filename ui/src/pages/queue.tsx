import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { CheckCheck, ChevronRight, Download, Info, Loader2, Pause, Play, RotateCcw, Search, Trash2, TriangleAlert, Upload } from "lucide-react";
import { type ReactNode, useEffect, useRef, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link, NavLink, useLocation } from "react-router";
import { toast } from "sonner";
import { api, body, type Schemas } from "../api/client";
import { useOutdated } from "../connection";
import { useActiveTorrents, useTorrentTab } from "../debrid-accounts";
import { ago, bytes, duration, num, pct, stamp } from "../format";
import { useLive } from "../live-sample";
import { useSettings } from "../settings";
import { cn } from "@/lib/utils";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { Empty, Failure, IconButton, InfoTip, Loading, NotRefreshed, PAGE, PageHeader, Pager, Panel, ReadFailure, ReleaseName, RowActions, Status } from "../ui";

const RING = 2 * Math.PI * 6;
const DAY_MS = 24 * 60 * 60 * 1000;
const SEEN = "infinidysk.queue.seen-through";
/** Fired on `window` after this tab changes the seen marker, so a mounted Queue reads it again. */
const SEEN_CHANGED = "infinidysk:queue-seen";
/**
 * Counts marker changes in this tab, including ones another tab made. An Undo acts only while
 * the count is the one its own mark left: the stored timestamp alone cannot tell a later mark of
 * the same imports from the mark the Undo belongs to.
 */
let seenChanges = 0;
// Registered once with the module, so marks from other tabs count while no Queue is on screen.
addEventListener("storage", (e) => {
  if (e.key !== SEEN && e.key !== null) return;
  seenChanges++;
  dispatchEvent(new Event(SEEN_CHANGED));
});

/** Stores the seen marker; `undefined` clears it. False when the browser refused to store it. */
function writeSeenThrough(value: number | undefined) {
  try {
    if (value === undefined) localStorage.removeItem(SEEN);
    else localStorage.setItem(SEEN, String(value));
    seenChanges++;
    dispatchEvent(new Event(SEEN_CHANGED));
    return true;
  } catch {
    return false;
  }
}

function readSeenThrough() {
  try {
    const value = localStorage.getItem(SEEN);
    return value !== null && value.trim() !== "" && Number.isSafeInteger(Number(value)) ? Number(value) : undefined;
  } catch {
    return undefined;
  }
}

/** The two lists are two pages with an address each, so neither loads, pages or marks the other as seen. */
export function QueueTabs() {
  const { t } = useTranslation();
  const queue = useQuery({ queryKey: ["queue"], queryFn: () => body(api.GET("/api/v1/queue")) }).data;
  const torrents = useActiveTorrents();
  // Nobody who only uses Usenet has to know about torrents.
  if (!useTorrentTab()) return null;
  const tabs = [
    { to: "/queue", label: t("queue.tabs.usenet"), count: queue?.length ?? 0 },
    { to: "/queue/torrents", label: t("queue.tabs.torrents"), count: torrents },
  ];
  return (
    <nav aria-label={t("queue.tabs.label")} className="mb-6 flex gap-1 border-b">
      {tabs.map(({ to, label, count }) => (
        <NavLink
          key={to}
          to={to}
          end
          className={({ isActive }) =>
            cn(
              "-mb-px flex h-9 items-center gap-2 border-b-2 px-3 transition-colors",
              isActive ? "border-primary font-medium" : "text-muted-foreground hover:text-foreground border-transparent",
            )
          }
        >
          {label}
          {count > 0 && (
            <>
              <span aria-hidden className="bg-foreground/10 text-muted-foreground min-w-5 rounded-full px-1.5 text-center text-xs leading-5 font-normal tabular-nums">
                {num(count)}
              </span>
              <span className="sr-only">{t("queue.tabs.running", { count })}</span>
            </>
          )}
        </NavLink>
      ))}
    </nav>
  );
}

/** How far something got, as a ring beside its percentage. */
export function Ring({ percent, label }: { percent: number; label: string }) {
  return (
    <svg
      viewBox="0 0 16 16"
      className="size-3.5 shrink-0 -rotate-90"
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={percent}
    >
      <circle cx="8" cy="8" r="6" fill="none" strokeWidth="2.5" className="stroke-muted" />
      <circle
        cx="8"
        cy="8"
        r="6"
        fill="none"
        strokeWidth="2.5"
        stroke="currentColor"
        strokeDasharray={RING}
        strokeDashoffset={RING * (1 - percent / 100)}
        className="transition-[stroke-dashoffset] duration-500"
      />
    </svg>
  );
}

function Importing({ id }: { id: string }) {
  const { t } = useTranslation();
  const outdated = useOutdated();
  // Kept fresh by the `live` server-sent event every 2 s.
  const live = useLive();
  const progress = live.data?.imports.find((i) => i.id === id);
  if (!progress) {
    return (
      <span className="text-primary inline-flex items-center gap-2">
        <Loader2 className="size-3.5 animate-spin" />
        {t("queue.status.importing")}
      </span>
    );
  }
  const eta = outdated || progress.eta_ms == null ? null : duration(Math.max(1, Math.round(progress.eta_ms / 1000)));
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <span className="text-primary inline-flex items-center gap-2 tabular-nums">
          <Ring percent={progress.percent} label={t("queue.importing.progress")} />
          {pct(progress.percent)}
          {eta && <span className="text-muted-foreground hidden sm:inline">· {t("queue.importing.time_left", { time: eta })}</span>}
        </span>
      </TooltipTrigger>
      <TooltipContent className="max-w-xs text-pretty">
        {eta ? (
          <span lang="en">{progress.step}</span>
        ) : (
          <Trans
            i18nKey="queue.importing.estimating"
            values={{ step: progress.step }}
            components={{ step: <span lang="en" /> }}
          />
        )}
      </TooltipContent>
    </Tooltip>
  );
}

function JobStatus({ job }: { job: Schemas["QueueJob"] }) {
  const { t } = useTranslation();
  switch (job.status) {
    case "importing":
      return <Importing id={job.id} />;
    case "waiting":
      return (
        <span title={job.retry_at ? t("queue.status.retrying", { time: stamp(job.retry_at) }) : undefined}>
          <Status tone="warning" compact>
            {t("queue.status.waiting")}
          </Status>
        </span>
      );
    case "paused":
      return (
        <Status tone="muted" compact>
          {t("queue.status.paused")}
        </Status>
      );
    default:
      return (
        <Status tone="muted" compact>
          {t("queue.status.queued")}
        </Status>
      );
  }
}

/** An active job's status; with an error from an earlier attempt, it opens that error. */
function ActiveStatus({ job }: { job: Schemas["QueueJob"] }) {
  const { t } = useTranslation();
  if (!job.last_error || job.status === "importing") return <JobStatus job={job} />;
  return (
    <ErrorDetails
      status={<JobStatus job={job} />}
      title={t("queue.error.last_attempt")}
      name={job.name}
      message={job.last_error}
      note={
        [
          job.attempts > 1 && t("queue.error.attempts", { count: job.attempts }),
          job.stuck_count > 0 && (job.stuck_count === 1 ? t("queue.error.stalled_once") : t("queue.error.stalled", { count: job.stuck_count })),
          job.retry_at && t("queue.error.next_try", { time: stamp(job.retry_at) }),
        ]
          .filter(Boolean)
          .join(" · ") || undefined
      }
    />
  );
}

/** A finished job's status; a failure with a message opens it. Only a job that kept its NZB can be retried. */
function FinishedStatus({ job, onRetry }: { job: Schemas["HistoryJob"]; onRetry: () => void }) {
  const { t } = useTranslation();
  if (job.status === "completed") {
    return (
      <Status tone="success" compact>
        {t("queue.status.completed")}
      </Status>
    );
  }
  const failed = (
    <Status tone="destructive" compact>
      {t("queue.status.failed")}
    </Status>
  );
  if (!job.fail_message) return failed;
  return (
    <ErrorDetails
      status={failed}
      title={t("queue.error.import_failed")}
      name={job.name}
      message={job.fail_message}
      note={job.has_nzb ? undefined : t("queue.error.no_nzb")}
      onRetry={job.has_nzb ? onRetry : undefined}
    />
  );
}

/** Size and relative time for the phone layout, with the absolute time on hover like the wide-screen cells. */
function Meta({ bytes: size, at, finished }: { bytes: number; at: number; finished?: boolean }) {
  const { t } = useTranslation();
  const when = finished ? t("queue.finished_at", { time: stamp(at) }) : t("queue.added_at", { time: stamp(at) });
  return (
    <>
      {bytes(size)} · <span title={when}>{ago(at)}</span>
    </>
  );
}

/**
 * The release name, with an optional reason under it, such as why an import failed.
 * Below `sm` the status, size and time columns are hidden: the name takes the row's width and wraps to two lines,
 * `status` and `meta` show on one line under it, and the reason keeps two lines (the status opens the full text),
 * so jobs that share a long prefix stay distinguishable on a phone.
 */
export function Name({
  name,
  href,
  reason,
  status,
  meta,
  detail,
  onReason,
}: {
  name: string;
  href?: string;
  reason?: string;
  status?: ReactNode;
  meta?: ReactNode;
  /** A line about the job itself, at every width. */
  detail?: ReactNode;
  /** Opens the details behind the reason. On a phone everything under the name does. */
  onReason?: () => void;
}) {
  const nameClass = "line-clamp-2 font-medium whitespace-normal wrap-anywhere sm:line-clamp-1";
  return (
    <TableCell className="w-full max-w-0">
      {href ? (
        <Link to={href} className={cn(nameClass, "hover:underline")} title={name}>
          <ReleaseName name={name} />
        </Link>
      ) : (
        <div className={nameClass} title={name}>
          <ReleaseName name={name} />
        </div>
      )}
      <div className={onReason && "relative"}>
        {(status || meta) && (
          <div className="text-muted-foreground mt-0.5 flex flex-wrap items-center gap-x-3 text-xs tabular-nums sm:hidden">
            {status && <span className="text-foreground">{status}</span>}
            {meta && <span>{meta}</span>}
          </div>
        )}
        {detail && <div className="text-muted-foreground text-xs whitespace-normal">{detail}</div>}
        {reason && (
          <div lang="en" className="text-muted-foreground line-clamp-2 text-xs whitespace-normal wrap-anywhere sm:line-clamp-none">
            {onReason ? (
              // Its touch area covers the status above it too, so a phone needs no menu to read why.
              <button type="button" aria-haspopup="dialog" className="hover:text-foreground text-left after:absolute hover:underline max-sm:after:inset-0 sm:relative sm:after:-inset-y-1 sm:after:inset-x-0" onClick={onReason}>
                {reason}
              </button>
            ) : (
              reason
            )}
          </div>
        )}
      </div>
    </TableCell>
  );
}

/** A status followed by an icon that opens the full error, which is too long for the row. */
function ErrorDetails({
  status,
  title,
  name,
  message,
  note,
  onRetry,
}: {
  status: ReactNode;
  title: string;
  name: string;
  message: string;
  note?: string;
  onRetry?: () => void;
}) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  return (
    <span className="inline-flex items-center gap-1">
      {status}
      <IconButton size="icon-xs" className="text-muted-foreground" label={t("queue.error.show")} onClick={() => setOpen(true)}>
        <Info />
      </IconButton>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent className="sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>{title}</DialogTitle>
            <DialogDescription className="break-all">
              <ReleaseName name={name} />
            </DialogDescription>
          </DialogHeader>
          <div lang="en" className="bg-muted/50 max-h-[60vh] overflow-auto rounded-md border p-3 font-mono text-xs wrap-anywhere whitespace-pre-wrap">
            {message}
          </div>
          {note && <p className="text-muted-foreground text-xs">{note}</p>}
          <DialogFooter>
            {onRetry && (
              <Button
                variant="outline"
                onClick={() => {
                  onRetry();
                  setOpen(false);
                }}
              >
                <RotateCcw />
                {t("queue.retry")}
              </Button>
            )}
            <Button onClick={() => setOpen(false)}>{t("common.close")}</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </span>
  );
}

/** Picks NZB files and queues each under the chosen category. */
function AddNzbs() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const settings = useSettings();
  const input = useRef<HTMLInputElement>(null);
  const [category, setCategory] = useState<string>();
  const sab = settings.data?.settings.sab;
  // Radix Select throws on an empty item value, so blanks never reach it.
  const categories = sab
    ? [...new Set([sab.manual_category, ...sab.categories].map((c) => c.trim()).filter(Boolean))]
    : [];
  const chosen = category ?? categories[0];
  const upload = useMutation({
    mutationFn: async (files: File[]) => {
      let queued = 0;
      for (const file of files) {
        const form = new FormData();
        if (chosen) form.append("category", chosen);
        form.append("nzb", file);
        try {
          await body(api.POST("/api/v1/queue", { body: {} as Schemas["Upload"], bodySerializer: () => form }));
          queued += 1;
        } catch (error) {
          toast.error(`${file.name}: ${(error as Error).message}`);
        }
      }
      return queued;
    },
    onSuccess: (queued) => {
      if (queued > 0) toast.success(t("queue.add.queued", { count: queued, category: chosen }));
    },
    // A refused NZB goes straight to history.
    onSettled: () => Promise.all(["queue", "history"].map((list) => client.invalidateQueries({ queryKey: [list] }))),
  });

  return (
    <div className="flex max-w-full min-w-0 items-center gap-2">
      <Select value={chosen ?? ""} onValueChange={setCategory} disabled={!sab}>
        <SelectTrigger size="sm" className={cn("max-w-56 min-w-0", !chosen && "w-44")} aria-label={t("queue.add.category_label")}>
          <SelectValue placeholder={t("queue.add.category")}>
            {chosen && (
              <span className="truncate">
                <Trans
                  i18nKey="queue.add.category_value"
                  values={{ category: chosen }}
                  components={{ muted: <span className="text-muted-foreground" /> }}
                />
              </span>
            )}
          </SelectValue>
        </SelectTrigger>
        <SelectContent>
          {categories.map((c) => (
            <SelectItem key={c} value={c}>
              {c}
            </SelectItem>
          ))}
        </SelectContent>
      </Select>
      <Button size="sm" disabled={!sab || upload.isPending} onClick={() => input.current?.click()}>
        {upload.isPending ? <Loader2 className="animate-spin" /> : <Upload />}
        {t("queue.add.button")}
      </Button>
      <input
        ref={input}
        type="file"
        accept=".nzb,.gz,.bz2,application/x-nzb,application/gzip,application/x-bzip2,application/octet-stream"
        multiple
        hidden
        onChange={(e) => {
          const files = Array.from(e.target.files ?? []);
          e.target.value = "";
          if (files.length > 0) upload.mutate(files);
        }}
      />
    </div>
  );
}

/** Finished downloads an Arr will not import for a reason only the user can settle, counted per Arr, and Arr queues too long to read in full. */
export function ArrIssues({ instances: all }: { instances: Schemas["ArrInstanceStatus"][] }) {
  const { t } = useTranslation();
  // Overview links here with this hash: open the list, since the Arr's messages are the point of the visit.
  const { hash } = useLocation();
  const instances = all
    .map((i) => ({ name: i.name, downloads: i.queue_issues.flatMap((issue) => (issue.kind === "download" ? [issue] : [])) }))
    .filter((i) => i.downloads.length > 0);
  const issues = instances.flatMap((i) => i.downloads.map((issue) => ({ arr: i.name, ...issue })));
  const partial = all.flatMap((i) => i.queue_issues.flatMap((issue) => (issue.kind === "partial_queue" ? [{ arr: i.name, ...issue }] : [])));
  return (
    <>
      {partial.length > 0 && (
        <Alert className="mb-6">
          <TriangleAlert className="text-warning-text" />
          <AlertTitle>
            {partial.length === 1
              ? partial.some((p) => p.total == null)
                ? t("queue.partial.title_single_maybe", { arr: partial[0]?.arr })
                : t("queue.partial.title_single", { arr: partial[0]?.arr })
              : partial.some((p) => p.total == null)
                ? t("queue.partial.title_several_maybe")
                : t("queue.partial.title_several")}
          </AlertTitle>
          <AlertDescription>
            {partial.map((p) => (
              <div key={p.arr}>
                {p.total != null
                  ? t("queue.partial.read_of_total", { arr: p.arr, read: p.read, count: p.total })
                  : t("queue.partial.read_more", { arr: p.arr, count: p.read })}
              </div>
            ))}
            <div>{t("queue.partial.note")}</div>
          </AlertDescription>
        </Alert>
      )}
      {issues.length > 0 && (
        <Alert id="arr-issues" className="mb-6 scroll-mt-4">
          <TriangleAlert className="text-warning-text" />
          <AlertTitle>
            {t("queue.issues.needs_you", { count: issues.length })}
          </AlertTitle>
          <AlertDescription>
            <div>{instances.map((i) => t("queue.issues.in_arr", { count: i.downloads.length, arr: i.name })).join(" · ")}</div>
            <Collapsible className="group/issues w-full" defaultOpen={hash === "#arr-issues"}>
              <CollapsibleTrigger className="text-muted-foreground hover:text-foreground relative mt-2 flex items-center gap-1 rounded-sm text-xs font-medium tracking-wide uppercase after:absolute after:-inset-x-2 after:-inset-y-3">
                <ChevronRight className="size-3.5 transition-transform group-data-[state=open]/issues:rotate-90" />
                {t("queue.issues.downloads")}
              </CollapsibleTrigger>
              <CollapsibleContent>
                <ul className="w-full divide-y">
                  {issues.map((issue, i) => (
                    <li key={i} className="min-w-0 py-2">
                      <div className="text-foreground truncate" title={issue.title}>
                        <ReleaseName name={issue.title} />
                        <span className="text-muted-foreground"> · {issue.arr}</span>
                      </div>
                      {/* The Arr's reason is what the user must act on, so it wraps instead of truncating. */}
                      {issue.messages.map((m, j) => (
                        <div key={j} lang="en" className="text-xs break-words text-pretty">
                          {m}
                        </div>
                      ))}
                    </li>
                  ))}
                </ul>
              </CollapsibleContent>
            </Collapsible>
          </AlertDescription>
        </Alert>
      )}
    </>
  );
}

/** Active jobs first, then finished ones, paged as one list. */
export function Queue() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [offset, setOffset] = useState(0);
  const [search, setSearch] = useState("");
  const [status, setStatus] = useState<"any" | Schemas["HistoryStatus"]>("any");
  const [seenThrough, setSeenThrough] = useState(readSeenThrough);
  // The toast's Undo can run after this page was left and opened again, and another tab can
  // move the marker: follow the stored value either way.
  useEffect(() => {
    const sync = () => {
      setSeenThrough(readSeenThrough());
      setOffset(0);
    };
    addEventListener(SEEN_CHANGED, sync);
    return () => removeEventListener(SEEN_CHANGED, sync);
  }, []);
  const term = search.trim();
  const filtered = term !== "" || status !== "any";
  const queue = useQuery({ queryKey: ["queue"], queryFn: () => body(api.GET("/api/v1/queue")) });
  const paused = useQuery({ queryKey: ["queue", "paused"], queryFn: () => body(api.GET("/api/v1/queue/paused")) });
  const setPaused = useMutation({
    mutationFn: (value: boolean) => body(api.PUT("/api/v1/queue/paused", { body: { paused: value } })),
    // The button turns with the answer, not only with the read that follows it.
    onSuccess: (state) => client.setQueryData(["queue", "paused"], state),
    onSettled: () => client.invalidateQueries({ queryKey: ["queue"] }),
  });
  const pauseJob = useMutation({
    mutationFn: ({ id, value }: { id: string; value: boolean }) =>
      body(api.PUT("/api/v1/queue/{id}/paused", { params: { path: { id } }, body: { paused: value } })),
    onSettled: () => client.invalidateQueries({ queryKey: ["queue"] }),
  });
  // Finished jobs filter on the server; active ones only by name, and not at all once a finished status is picked.
  const queued =
    queue.data?.filter((job) => status === "any" && (!term || job.name.toLowerCase().includes(term.toLowerCase()))) ?? [];
  const active = queued.slice(offset, offset + PAGE);
  const historyOffset = Math.max(0, offset - queued.length);
  const historyLimit = PAGE - active.length;
  const seenActive = !filtered && seenThrough !== undefined;
  const historyQuery = {
    limit: historyLimit + 1,
    offset: historyOffset,
    search: term || undefined,
    status: status === "any" ? undefined : status,
    // Search and status filters include the full history.
    failed_max_age_ms: filtered ? undefined : DAY_MS,
    finished_after_ms: filtered ? undefined : seenThrough,
  };
  const history = useQuery({
    queryKey: ["history", historyQuery],
    queryFn: () => body(api.GET("/api/v1/history", { params: { query: historyQuery } })),
    // Not `isSuccess`: a failed refresh keeps the queue, and with it the filters and the pages of the history.
    enabled: queue.data !== undefined,
    refetchInterval: filtered ? false : 60_000,
    placeholderData: keepPreviousData,
  });
  const arrs = useQuery({ queryKey: ["arr-status"], queryFn: () => body(api.GET("/api/v1/arr/status")), refetchInterval: 10_000 });
  const removeJob = useMutation({
    mutationFn: (id: string) => body(api.DELETE("/api/v1/queue/{id}", { params: { path: { id } } })),
    onSettled: () => client.invalidateQueries({ queryKey: ["queue"] }),
  });
  const removeHistory = useMutation({
    mutationFn: (id: string) => body(api.DELETE("/api/v1/history/{id}", { params: { path: { id } } })),
    onSettled: () => client.invalidateQueries({ queryKey: ["history"] }),
  });
  const retry = useMutation({
    mutationFn: (id: string) => body(api.POST("/api/v1/history/{id}/retry", { params: { path: { id } } })),
    onSuccess: () => toast.success(t("queue.toast.queued_again")),
    onSettled: () => client.invalidateQueries({ queryKey: ["queue"] }),
  });
  const removeError = removeJob.error ?? removeHistory.error ?? retry.error ?? setPaused.error ?? pauseJob.error;
  const finished = history.data?.slice(0, historyLimit) ?? [];
  const more = queued.length > offset + PAGE || (history.data?.length ?? 0) > historyLimit;
  const blank = offset === 0 && active.length === 0 && finished.length === 0 && !filtered;
  const canMarkSeen = !filtered && !history.isPlaceholderData && (history.data?.length ?? 0) > 0;
  // Check for hidden history when blank. On later pages, get the newest finish time across all pages.
  const anyHistory = useQuery({
    queryKey: ["history", { limit: 1 }],
    queryFn: () => body(api.GET("/api/v1/history", { params: { query: { limit: 1 } } })),
    enabled: history.data !== undefined && (blank || (canMarkSeen && historyOffset > 0)),
  });
  // Use the server's timestamps so a fast browser clock can't hide future imports.
  const newest = (historyOffset === 0 ? history.data : anyHistory.data)?.[0]?.created_at;
  const markSeenUnavailable = historyOffset > 0 && (anyHistory.isFetching || anyHistory.isError);
  const setSeen = (value: number | undefined) => {
    setSeenThrough(value);
    setOffset(0);
    return writeSeenThrough(value);
  };
  const markSeen = (at: number) => {
    // Another tab may already have marked newer imports.
    const before = readSeenThrough();
    const through = Math.max(at, before ?? at);
    if (!setSeen(through)) {
      toast.warning(t("queue.toast.finished_seen_not_saved"));
      return;
    }
    const mark = seenChanges;
    toast.success(t("queue.toast.marked_finished_seen"), {
      action: {
        label: t("queue.toast.undo"),
        // Only while nothing has changed the marker since, in this tab or another: a later
        // mark, even of the same imports, or Show all wins.
        // Writes storage only: the Queue on screen, maybe a newer one, follows SEEN_CHANGED.
        onClick: () => {
          if (seenChanges === mark) writeSeenThrough(before);
        },
      },
    });
  };
  const error = queue.error ?? history.error;
  const clearFilters = () => {
    setSearch("");
    setStatus("any");
    setOffset(0);
  };

  return (
    <>
      <PageHeader
        title={t("queue.title")}
        description={t("queue.description")}
      >
        {queue.data && queue.data.length > 0 && (
          <span className="text-muted-foreground whitespace-nowrap tabular-nums">
            {t("queue.jobs_size", {
              count: queue.data.length,
              size: bytes(queue.data.reduce((sum, job) => sum + job.total_bytes, 0)),
            })}
          </span>
        )}
        {/* It is there from the start, so the header does not wrap and push the list down once the answer comes. */}
        {(paused.data || paused.isPending) && (
          <Button
            size="sm"
            variant="outline"
            disabled={!paused.data || setPaused.isPending}
            onClick={() => paused.data && setPaused.mutate(!paused.data.paused)}
          >
            {paused.data?.paused ? <Play /> : <Pause />}
            {paused.data?.paused ? t("queue.resume_queue") : t("queue.pause_queue")}
          </Button>
        )}
        <AddNzbs />
      </PageHeader>
      <QueueTabs />
      {paused.data?.paused && (
        <Alert className="mb-6">
          <TriangleAlert className="text-warning-text" />
          <AlertTitle>{t("queue.paused.title")}</AlertTitle>
          <AlertDescription>{t("queue.paused.description")}</AlertDescription>
        </Alert>
      )}
      {removeError && <Failure error={removeError} className="mb-6" />}
      {/* The table shows the error of its own reads. Without the others nobody knows whether something is held up. */}
      <ReadFailure query={[arrs, paused].filter((read) => !read.data)} className="mb-6" />
      <ArrIssues instances={arrs.data?.instances ?? []} />
      <NotRefreshed query={[queue, history, arrs, paused]} className="mb-3" />
      {error && (!queue.data || !history.data) ? (
        <Failure error={error} />
      ) : !queue.data || !history.data || (blank && !anyHistory.data && !anyHistory.isError) ? (
        <Loading />
      ) : blank && !anyHistory.isError && !anyHistory.isFetching && anyHistory.data?.length === 0 ? (
        <Empty title={t("queue.empty.title")}>{t("queue.empty.description")}</Empty>
      ) : (
        <>
          <div className="mb-3 flex flex-wrap items-center gap-2">
            <div className="relative min-w-40 flex-1 sm:max-w-80">
              <Search className="text-muted-foreground pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2" aria-hidden />
              <Input
                className="pl-8"
                placeholder={t("queue.search")}
                aria-label={t("queue.search")}
                value={search}
                onChange={(e) => {
                  setSearch(e.target.value);
                  setOffset(0);
                }}
              />
            </div>
            <Select
              value={status}
              onValueChange={(v) => {
                setStatus(v as typeof status);
                setOffset(0);
              }}
            >
              <SelectTrigger className="w-36" aria-label={t("queue.filter.label")}>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="any">{t("queue.filter.any")}</SelectItem>
                <SelectItem value="completed">{t("queue.status.completed")}</SelectItem>
                <SelectItem value="failed">{t("queue.status.failed")}</SelectItem>
              </SelectContent>
            </Select>
            {canMarkSeen && newest !== undefined && (seenThrough === undefined || newest > seenThrough) && (
              // InfoTip, not a hover tooltip: the explanation must open on tap and keyboard before the action runs.
              <span className="ml-auto inline-flex items-center gap-2">
                <InfoTip label={t("queue.action.mark_seen_about")}>{t("queue.action.mark_finished_seen_hint")}</InfoTip>
                <Button
                  variant="outline"
                  size="sm"
                  aria-disabled={markSeenUnavailable || undefined}
                  className="aria-disabled:opacity-50"
                  onClick={() => {
                    if (!markSeenUnavailable) markSeen(newest);
                  }}
                >
                  <CheckCheck aria-hidden />
                  {t("queue.action.mark_seen")}
                </Button>
              </span>
            )}
          </div>
          {seenActive && !blank && (
            <p className="text-muted-foreground mb-3 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
              <span>{t("queue.seen.hidden")}</span>
              <Button
                variant="link"
                size="sm"
                className="relative h-auto p-0 text-xs after:absolute after:-inset-x-2 after:-inset-y-1.5"
                onClick={() => setSeen(undefined)}
              >
                {t("queue.seen.show_all")}
              </Button>
            </p>
          )}
          {anyHistory.isEnabled && anyHistory.error && <Failure error={anyHistory.error} className="mb-3 break-all" />}
          {blank ? (
            <div className="rounded-lg border border-dashed px-6 py-10 text-center">
              <p className="font-medium">{t("queue.quiet.no_new_imports")}</p>
              <p className="text-muted-foreground mt-1">{t("queue.quiet.hidden_finished")}</p>
              <div className="mt-4 flex flex-wrap justify-center gap-2">
                {seenThrough !== undefined && (
                  <Button variant="outline" size="sm" onClick={() => setSeen(undefined)}>
                    {t("queue.seen.show_all")}
                  </Button>
                )}
                {seenThrough !== undefined && (
                  <Button variant="outline" size="sm" onClick={() => setStatus("completed")}>
                    {t("queue.quiet.show_completed")}
                  </Button>
                )}
                <Button variant="outline" size="sm" onClick={() => setStatus("failed")}>
                  {t("queue.quiet.show_failed")}
                </Button>
              </div>
            </div>
          ) : offset === 0 && active.length === 0 && finished.length === 0 ? (
            <div className="rounded-lg border border-dashed px-6 py-10 text-center">
              <p className="font-medium">{t("common.no_results")}</p>
              <p className="text-muted-foreground mt-1">
                {term ? t("queue.no_results.search", { term }) : t("queue.no_results.status")}
              </p>
              <Button variant="outline" size="sm" className="mt-4" onClick={clearFilters}>
                {t("common.clear_filters")}
              </Button>
            </div>
          ) : (
            <>
              <Panel>
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>{t("queue.column.name")}</TableHead>
                      <TableHead className="hidden w-32 md:table-cell">{t("queue.column.category")}</TableHead>
                      <TableHead className="hidden w-24 text-right sm:table-cell">{t("queue.column.size")}</TableHead>
                      <TableHead className="hidden sm:table-cell">{t("queue.column.status")}</TableHead>
                      <TableHead className="hidden w-24 text-right lg:table-cell">
                        <span className="inline-flex items-center gap-1">
                          {t("queue.column.took")}
                          <InfoTip label={t("queue.column.took_about")}>{t("queue.column.took_hint")}</InfoTip>
                        </span>
                      </TableHead>
                      <TableHead className="hidden w-28 sm:table-cell">{t("queue.column.time")}</TableHead>
                      <TableHead className="w-20">
                        <span className="sr-only">{t("common.actions")}</span>
                      </TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {active.map((job) => (
                      <TableRow key={job.id}>
                        <Name name={job.name} status={<ActiveStatus job={job} />} meta={<Meta bytes={job.total_bytes} at={job.created_at} />} />
                        <TableCell className="text-muted-foreground hidden md:table-cell">{job.category}</TableCell>
                        <TableCell className="hidden text-right tabular-nums sm:table-cell">{bytes(job.total_bytes)}</TableCell>
                        <TableCell className="hidden sm:table-cell">
                          <ActiveStatus job={job} />
                        </TableCell>
                        <TableCell className="text-muted-foreground hidden text-right lg:table-cell">–</TableCell>
                        <TableCell className="text-muted-foreground hidden sm:table-cell" title={t("queue.added_at", { time: stamp(job.created_at) })}>
                          {ago(job.created_at)}
                        </TableCell>
                        <TableCell>
                          <RowActions
                            name={job.name}
                            actions={[
                              job.status !== "importing" && {
                                label: job.status === "paused" ? t("queue.action.resume") : t("queue.action.pause"),
                                icon: job.status === "paused" ? <Play /> : <Pause />,
                                disabled: pauseJob.isPending,
                                onSelect: () => pauseJob.mutate({ id: job.id, value: job.status !== "paused" }),
                              },
                              { label: t("queue.action.download_nzb"), icon: <Download />, href: `/api/v1/queue/${job.id}/nzb` },
                              {
                                label: t("queue.action.remove"),
                                icon: <Trash2 />,
                                onSelect: () => removeJob.mutate(job.id),
                                confirm: { title: t("queue.action.remove_queue_title"), message: job.name, confirm: t("queue.action.remove") },
                              },
                            ]}
                          />
                        </TableCell>
                      </TableRow>
                    ))}
                    {finished.map((job) => (
                      <TableRow key={job.id}>
                        <Name
                          name={job.name}
                          href={job.status === "completed" && job.path ? `/explorer?${new URLSearchParams({ search: `${job.path}/` })}` : undefined}
                          reason={job.status === "failed" ? job.fail_message?.split("\n", 1)[0] : undefined}
                          status={<FinishedStatus job={job} onRetry={() => retry.mutate(job.id)} />}
                          meta={<Meta bytes={job.total_bytes} at={job.created_at} finished />}
                        />
                        <TableCell className="text-muted-foreground hidden md:table-cell">{job.category}</TableCell>
                        <TableCell className="hidden text-right tabular-nums sm:table-cell">{bytes(job.total_bytes)}</TableCell>
                        <TableCell className="hidden sm:table-cell">
                          <FinishedStatus job={job} onRetry={() => retry.mutate(job.id)} />
                        </TableCell>
                        <TableCell className="text-muted-foreground hidden text-right tabular-nums lg:table-cell">
                          {job.download_seconds > 0 ? duration(job.download_seconds) : "–"}
                        </TableCell>
                        <TableCell className="text-muted-foreground hidden sm:table-cell" title={t("queue.finished_at", { time: stamp(job.created_at) })}>
                          {ago(job.created_at)}
                        </TableCell>
                        <TableCell>
                          <RowActions
                            name={job.name}
                            actions={[
                              job.status === "failed" && job.has_nzb && {
                                label: t("queue.retry"),
                                icon: <RotateCcw />,
                                disabled: retry.isPending,
                                onSelect: () => retry.mutate(job.id),
                              },
                              job.has_nzb && { label: t("queue.action.download_nzb"), icon: <Download />, href: `/api/v1/history/${job.id}/nzb` },
                              {
                                label: t("queue.action.remove"),
                                icon: <Trash2 />,
                                onSelect: () => removeHistory.mutate(job.id),
                                confirm: {
                                  title: t("queue.action.remove_history_title"),
                                  message: t("queue.action.remove_history_message"),
                                  confirm: t("queue.action.remove"),
                                },
                              },
                            ]}
                          />
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              </Panel>
              <Pager offset={offset} more={more} onChange={setOffset} />
            </>
          )}
        </>
      )}
    </>
  );
}
