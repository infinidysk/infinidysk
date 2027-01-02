import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { CircleCheck, CircleMinus, Info, Loader2, Pause, Play, Plus, RotateCcw, Search, Trash2, TriangleAlert, Upload, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link, useSearchParams } from "react-router";
import { toast } from "sonner";
import { api, body, type Schemas } from "../api/client";
import { useOutdated } from "../connection";
import { addBlurbs, type Policy, policyId, policyTitles, serviceNames, suggestedPolicy } from "../debrid";
import { ago, bytes, duration, rate, stamp } from "../format";
import type { MessageKey } from "../i18n";
import { JobProgress } from "../progress";
import { type Settings, TO_TITLE, useSettings } from "../settings";
import { cn } from "@/lib/utils";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import {
  Empty,
  Fact,
  Failure,
  Field,
  IconButton,
  inlineLink,
  Loading,
  NotRefreshed,
  OptionCards,
  PAGE,
  PageHeader,
  Pager,
  pageWithin,
  Panel,
  ReadFailure,
  ReleaseName,
  RowActions,
  Status,
  useDiscardGuard,
} from "../ui";
import { ArrIssues, Name, QueueTabs } from "./queue";

type Job = Schemas["TorrentJobView"];
type State = Schemas["TorrentState"];
type Result = Schemas["AddResult"];
type Filter = "any" | "active" | "completed" | "failed" | "refused";

const TORRENTS = ["torrents"];
/** How often running jobs are read again. Their progress sends no event. */
const PROGRESS_MS = 3000;
/** Files of one request, as the server limits it. */
const MAX_ADDED = 50;

/** The status of an unfinished job in a word or two. The step of one that runs stands above its bar. */
const running: Record<Exclude<State, "completed" | "failed" | "cancelled">, MessageKey> = {
  submitted: "torrents.state.submitted",
  adding: "torrents.status.adding",
  resolving: "torrents.state.resolving",
  downloading: "torrents.state.downloading",
  verifying: "torrents.status.checking",
  publishing: "torrents.status.adding",
};

/** What a job does while it runs. In the other unfinished states it waits: for its turn, or for the service. */
const steps = {
  adding: "torrents.state.adding",
  downloading: "torrents.state.downloading",
  verifying: "torrents.state.verifying",
  publishing: "torrents.state.publishing",
} satisfies Partial<Record<State, MessageKey>>;

const isRunning = (state: State): state is keyof typeof running => state in running;

const listOf = (query: { list: "active" | "finished"; state?: State; refused?: boolean; search?: string; limit: number; offset: number }) =>
  body(api.GET("/api/v1/torrents", { params: { query } }));

/** Torrent jobs, running ones first, paged as one list. The Usenet tab knows nothing of them. */
export function Torrents() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const settingsRead = useSettings();
  const settings = settingsRead.data?.settings;
  const [offset, setOffset] = useState(0);
  const [search, setSearch] = useState("");
  // The Download client page links to what was refused.
  const [params] = useSearchParams();
  const [filter, setFilter] = useState<Filter>(params.get("status") === "refused" ? "refused" : "any");
  const [adding, setAdding] = useState(false);
  const [shown, setShown] = useState<string>();
  const term = search.trim() || undefined;
  const filtered = !!term || filter !== "any";
  const refresh = () => client.invalidateQueries({ queryKey: TORRENTS });

  // The filters for finished jobs leave the running ones out, as on the Usenet tab.
  const withRunning = filter === "any" || filter === "active";
  const active = useQuery({
    queryKey: [...TORRENTS, "active", { term, offset }],
    queryFn: () => listOf({ list: "active", search: term, limit: PAGE, offset }),
    enabled: withRunning,
    refetchInterval: (query) => (query.state.data?.total ? PROGRESS_MS : false),
    placeholderData: keepPreviousData,
  });
  const jobs = withRunning ? (active.data?.torrents ?? []) : [];
  const before = withRunning ? (active.data?.total ?? 0) : 0;
  const limit = PAGE - jobs.length;
  const finishedQuery = {
    list: "finished" as const,
    state: filter === "completed" ? ("completed" as const) : undefined,
    refused: filter === "refused" ? true : undefined,
    search: term,
    // One more than fits tells whether another page follows; a full page of running jobs still needs the total.
    limit: Math.max(1, limit),
    offset: Math.max(0, offset - before),
    ...(filter === "failed" && { state: "failed" as const, refused: false }),
  };
  const finished = useQuery({
    queryKey: [...TORRENTS, "finished", finishedQuery],
    queryFn: () => listOf(finishedQuery),
    enabled: filter !== "active" && (!withRunning || !!active.data),
    placeholderData: keepPreviousData,
  });
  const ended = filter === "active" ? [] : (finished.data?.torrents.slice(0, limit) ?? []);
  // The two answers are from different moments, so a job that ended in between is in both. It gets one row.
  const rows = [...jobs.filter((job) => !ended.some((other) => other.id === job.id)), ...ended];
  const total = before + (filter === "active" ? 0 : (finished.data?.total ?? 0));
  // A list that got shorter shows its last page, not an empty one.
  const settled = (!withRunning || (!!active.data && !active.isPlaceholderData)) && (filter === "active" || (!!finished.data && !finished.isPlaceholderData));
  useEffect(() => {
    if (settled) setOffset((current) => pageWithin(current, total));
  }, [settled, total]);
  const arrs = useQuery({ queryKey: ["arr-status"], queryFn: () => body(api.GET("/api/v1/arr/status")), refetchInterval: 10_000 });
  const paused = useQuery({ queryKey: [...TORRENTS, "paused"], queryFn: () => body(api.GET("/api/v1/torrents/paused")) });

  // Both share the place of their error, so the one that starts takes away what is left of the other.
  const forget = (other: { isPending: boolean; reset: () => void }) => {
    if (!other.isPending) other.reset();
  };
  const setPaused = useMutation({
    onMutate: (): void => forget(act),
    mutationFn: (value: boolean) => body(api.PUT("/api/v1/torrents/paused", { body: { paused: value } })),
    onSettled: refresh,
  });
  const act = useMutation({
    onMutate: (): void => forget(setPaused),
    mutationFn: ({ id, action }: { id: string; action: "pause" | "resume" | "retry" | "remove" }) => {
      const params = { params: { path: { id } } };
      if (action === "pause") return body(api.POST("/api/v1/torrents/{id}/pause", params));
      if (action === "resume") return body(api.POST("/api/v1/torrents/{id}/resume", params));
      if (action === "retry") return body(api.POST("/api/v1/torrents/{id}/retry", params));
      return body(api.POST("/api/v1/torrents/delete", { body: { ids: [id] } })).then(() => undefined);
    },
    onSuccess: (_, { action }) => {
      if (action === "retry") toast.success(t("torrents.toast.retried"));
    },
    onSettled: refresh,
  });
  const failure = act.error ?? setPaused.error;
  // A failed poll keeps what is there, below its failure. Only a list that never came gives way to it.
  const error = (withRunning && !active.data ? active.error : null) ?? (filter !== "active" && !finished.data ? finished.error : null);
  const lists = [...(withRunning ? [active] : []), ...(filter !== "active" ? [finished] : [])];
  const old = useOutdated() || active.isError;
  const loading = !error && ((withRunning && active.isPending) || (filter !== "active" && finished.isPending));
  const nothing = jobs.length === 0 && ended.length === 0;
  const accounts = settings?.debrid.accounts;
  // Torrents can be added to an account that is switched on.
  const noAccount = !!accounts && !accounts.some((a) => a.enabled !== false);
  const clearFilters = () => {
    setSearch("");
    setFilter("any");
    setOffset(0);
  };
  const addButton = (variant: "default" | "outline") => (
    <Button size={variant === "default" ? "sm" : "default"} variant={variant} disabled={!settings || noAccount} onClick={() => setAdding(true)}>
      <Plus />
      {t("torrents.add.button")}
    </Button>
  );

  return (
    <>
      <PageHeader title={t("queue.title")} description={t("torrents.description")} tab={[t("queue.tabs.torrents"), t("queue.title")]}>
        {/* It is there from the start, so the header does not wrap and push the list down once the answer comes. */}
        {(paused.data || paused.isPending) && (
          <Button size="sm" variant="outline" disabled={!paused.data || setPaused.isPending} onClick={() => paused.data && setPaused.mutate(!paused.data.paused)}>
            {paused.data?.paused ? <Play /> : <Pause />}
            {paused.data?.paused ? t("torrents.resume_all") : t("torrents.pause_all")}
          </Button>
        )}
        {addButton("default")}
      </PageHeader>
      <QueueTabs />
      {paused.data?.paused && (
        <Alert className="mb-6">
          <TriangleAlert className="text-warning-text" />
          <AlertTitle>{t("torrents.paused.title")}</AlertTitle>
          <AlertDescription>{t("torrents.paused.description")}</AlertDescription>
        </Alert>
      )}
      {noAccount && (
        <Alert className="mb-6">
          <TriangleAlert className="text-warning-text" />
          <AlertDescription>
            <p>
              <Trans
                i18nKey={accounts.length === 0 ? "torrents.no_account" : "torrents.all_disabled"}
                components={{ settings_link: <Link to="/settings/debrid" state={TO_TITLE} className={inlineLink} /> }}
              />
            </p>
          </AlertDescription>
        </Alert>
      )}
      {failure && <Failure error={failure} className="mb-6" />}
      {/* The table shows the error of its own reads. Without the others nobody knows whether something is held up. */}
      <ReadFailure query={[arrs, paused, settingsRead].filter((read) => !read.data)} className="mb-6" />
      <ArrIssues instances={arrs.data?.instances ?? []} />
      <NotRefreshed query={[...lists, arrs, paused, settingsRead]} className="mb-3" />
      {loading && !filtered ? (
        <Loading />
      ) : !error && nothing && !filtered && offset === 0 ? (
        <Empty title={t("torrents.empty.title")} action={!noAccount && addButton("outline")}>
          {t("torrents.empty.description")}
        </Empty>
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
              value={filter}
              onValueChange={(value) => {
                setFilter(value as Filter);
                setOffset(0);
              }}
            >
              <SelectTrigger className="w-36" aria-label={t("queue.filter.label")}>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="any">{t("queue.filter.any")}</SelectItem>
                <SelectItem value="active">{t("torrents.filter.active")}</SelectItem>
                <SelectItem value="completed">{t("torrents.state.completed")}</SelectItem>
                <SelectItem value="failed">{t("torrents.state.failed")}</SelectItem>
                <SelectItem value="refused">{t("torrents.state.refused")}</SelectItem>
              </SelectContent>
            </Select>
          </div>
          {error ? (
            <Failure error={error} />
          ) : loading ? (
            <Loading />
          ) : nothing ? (
            <div className="rounded-lg border border-dashed px-6 py-10 text-center">
              <p className="font-medium">{t("common.no_results")}</p>
              <p className="text-muted-foreground mt-1">{term ? t("queue.no_results.search", { term }) : t("torrents.no_results")}</p>
              <Button variant="outline" size="sm" className="mt-4" onClick={clearFilters}>
                {t("common.clear_filters")}
              </Button>
            </div>
          ) : (
            <Panel className={cn((active.isPlaceholderData || finished.isPlaceholderData) && "opacity-80")}>
              <Table>
                <TableHeader>
                  <TableRow>
                    <TableHead>{t("queue.column.name")}</TableHead>
                    <TableHead className="hidden w-32 md:table-cell">{t("queue.column.category")}</TableHead>
                    <TableHead className="hidden w-24 text-right sm:table-cell">{t("queue.column.size")}</TableHead>
                    <TableHead className="hidden w-48 sm:table-cell">{t("queue.column.status")}</TableHead>
                    <TableHead className="hidden w-28 sm:table-cell">{t("queue.column.time")}</TableHead>
                    <TableHead className="w-20">
                      <span className="sr-only">{t("common.actions")}</span>
                    </TableHead>
                  </TableRow>
                </TableHeader>
                <TableBody>
                  {rows.map((job) => (
                    <Row
                      key={job.id}
                      job={job}
                      old={old}
                      busy={act.isPending}
                      onAct={(action) => act.mutate({ id: job.id, action })}
                      onDetails={() => setShown(job.id)}
                    />
                  ))}
                </TableBody>
              </Table>
            </Panel>
          )}
          {!error && <Pager offset={offset} more={offset + PAGE < total} onChange={setOffset} />}
        </>
      )}
      {settings && <AddTorrents open={adding} settings={settings} onClose={() => setAdding(false)} onAdded={() => {
            forget(act);
            forget(setPaused);
            void refresh();
          }} />}
      {shown && <Details key={shown} id={shown} onClose={() => setShown(undefined)} />}
    </>
  );
}

/** Which app sent the torrent, and where it goes: "Sonarr · TorBox". */
function Origin({ job }: { job: Job }) {
  const { t } = useTranslation();
  const from = job.added_by === "client" ? (job.client ?? t("torrents.from.removed_login")) : job.added_by === "library" ? t("torrents.from.library") : t("torrents.from.hand");
  return (
    <span className="wrap-anywhere">
      {from}
      {job.account && ` · ${job.account_name ?? t("torrents.account_removed")}`}
    </span>
  );
}

function Row({ job, old, busy, onAct, onDetails }: { job: Job; old: boolean; busy: boolean; onAct: (action: "pause" | "resume" | "retry" | "remove") => void; onDetails: () => void }) {
  const { t } = useTranslation();
  const at = job.finished_at ?? job.created_at;
  const time = stamp(at);
  const live = isRunning(job.state);
  const sent = job.added_by === "client";
  const service = job.service && serviceNames[job.service];
  const size = job.total_bytes > 0 ? bytes(job.total_bytes) : "–";
  return (
    <TableRow>
      <Name
        name={job.name}
        href={job.state === "completed" && job.path ? `/explorer?${new URLSearchParams({ search: `${job.path}/` })}` : undefined}
        // Under a running job only while it waits: an old reason says nothing about what it does now.
        reason={job.state === "failed" || job.waiting ? (job.reason ?? undefined) : undefined}
        onReason={onDetails}
        status={<JobStatus job={job} old={old} />}
        meta={
          <>
            {job.total_bytes > 0 && `${bytes(job.total_bytes)} · `}
            <span title={time}>{ago(at)}</span>
          </>
        }
        detail={<Origin job={job} />}
      >
        <Progress job={job} old={old} className="mt-1.5 max-w-xl pb-0.5" />
      </Name>
      <TableCell className="text-muted-foreground hidden md:table-cell">{job.category}</TableCell>
      <TableCell className="hidden text-right tabular-nums sm:table-cell">{size}</TableCell>
      <TableCell className="hidden sm:table-cell">
        <JobStatus job={job} old={old} />
      </TableCell>
      <TableCell className="text-muted-foreground hidden sm:table-cell" title={live ? t("queue.added_at", { time }) : t("queue.finished_at", { time })}>
        {ago(at)}
      </TableCell>
      <TableCell>
        <RowActions
          name={job.name}
          actions={[
            live && {
              label: job.paused ? t("queue.action.resume") : t("queue.action.pause"),
              icon: job.paused ? <Play /> : <Pause />,
              disabled: busy,
              onSelect: () => onAct(job.paused ? "resume" : "pause"),
            },
            // An app that was refused went on to another release and would never see this one.
            job.state === "failed" && !(job.refused && job.added_by === "client") && {
              label: t("queue.retry"),
              icon: <RotateCcw />,
              disabled: busy,
              onSelect: () => onAct("retry"),
            },
            { label: t("torrents.action.details"), icon: <Info />, onSelect: onDetails },
            {
              label: t("queue.action.remove"),
              icon: <Trash2 />,
              disabled: busy,
              onSelect: () => onAct("remove"),
              confirm: {
                title: t("torrents.remove.title"),
                // Only a job of a login has an Arr that sees it.
                message: live
                  ? !service
                    ? t("torrents.remove.running_unknown")
                    : sent
                      ? t("torrents.remove.running", { service })
                      : t("torrents.remove.running_by_hand", { service })
                  : sent
                    ? t("torrents.remove.finished")
                    : t("torrents.remove.finished_by_hand"),
                confirm: t("queue.action.remove"),
              },
            },
          ]}
        />
      </TableCell>
    </TableRow>
  );
}

/** `old`: the server may be further by now, so a running job is not shown as one. */
function JobStatus({ job, old }: { job: Job; old: boolean }) {
  const { t } = useTranslation();
  if (job.state === "completed") return <Status tone="success" compact>{t("torrents.state.completed")}</Status>;
  if (job.state === "cancelled") return <Status tone="muted" compact>{t("torrents.state.cancelled")}</Status>;
  if (job.state === "failed")
    // Refusing is what the login was told to do, so it is no problem to solve.
    return job.refused ? <Status tone="muted" compact>{t("torrents.state.refused")}</Status> : <Status tone="destructive" compact>{t("torrents.state.failed")}</Status>;
  if (job.paused) return <Status tone="muted" compact>{t("queue.status.paused")}</Status>;
  if (job.waiting)
    return (
      <span title={job.retry_at ? t("queue.status.retrying", { time: stamp(job.retry_at) }) : undefined}>
        <Status tone="warning" compact>{t("queue.status.waiting")}</Status>
      </span>
    );
  return <Status tone={old || !stepOf(job) ? "muted" : "primary"} compact>{t(running[job.state])}</Status>;
}

/** The step of a job that runs now, so none while it is held. */
const stepOf = ({ state, paused, waiting }: Job) => (!paused && !waiting && state in steps ? (state as keyof typeof steps) : undefined);

/** What a running job does, how far it is and how long it still takes. `old`: nothing moves, and there is no speed or time. */
function Progress({ job, old, className, announced }: { job: Job; old: boolean; className?: string; announced?: boolean }) {
  const { t } = useTranslation();
  const step = stepOf(job);
  if (!step) return null;
  const downloading = step === "downloading";
  const counted = step === "verifying" && job.files_to_check > 0;
  const [done, total] = downloading ? [job.done_bytes, job.total_bytes] : counted ? [job.checked_files, job.files_to_check] : [0, 0];
  const speed = downloading && !old ? job.speed_bps : 0;
  const text = counted
    ? t("torrents.checking", { done, count: total })
    : downloading && job.service
      ? t("torrents.downloading_at", { service: serviceNames[job.service] })
      : t(steps[step]);
  return (
    <JobProgress
      className={className}
      label={t("torrents.progress", { name: job.name })}
      step={<span role={announced && !counted ? "status" : undefined}>{text}</span>}
      // Rounded down: 100% is a download that is there.
      percent={total > 0 ? Math.min(100, Math.floor((done / total) * 100)) : undefined}
      aside={speed > 0 && total > done ? t("progress.time_left", { time: duration(Math.max(1, Math.round((total - done) / speed))) }) : undefined}
      idleMs={old ? 0 : job.idle_ms}
      old={old}
    >
      {downloading && total > 0 && (
        <>
          <span>{t("torrents.amount", { done: bytes(done), total: bytes(total) })}</span>
          {speed > 0 && <span>{rate(speed)}</span>}
        </>
      )}
    </JobProgress>
  );
}

/** Everything known about one job, with the files of its torrent. */
function Details({ id, onClose }: { id: string; onClose: () => void }) {
  const { t } = useTranslation();
  const details = useQuery({
    queryKey: [...TORRENTS, "job", id],
    queryFn: () => body(api.GET("/api/v1/torrents/{id}", { params: { path: { id } } })),
    refetchInterval: (query) => (query.state.data && isRunning(query.state.data.state) ? PROGRESS_MS : false),
  });
  const job = details.data;
  const old = useOutdated() || details.isError;
  return (
    <Sheet open onOpenChange={(open) => !open && onClose()}>
      <SheetContent className="gap-0 data-[side=right]:w-full data-[side=right]:sm:max-w-xl">
        <SheetHeader className="border-b pr-12">
          <SheetTitle className="wrap-anywhere">{job ? <ReleaseName name={job.name} /> : t("torrents.details.title")}</SheetTitle>
          <SheetDescription>{job ? <Origin job={job} /> : "\u00a0"}</SheetDescription>
        </SheetHeader>
        <div className="min-h-0 flex-1 space-y-6 overflow-y-auto p-4">
          <ReadFailure query={details} modal />
          {!job ? (
            !details.error && <Loading />
          ) : (
            <>
              {job.reason && (
                <div className="space-y-2">
                  <div lang="en" className="bg-muted/50 rounded-md border p-3 text-sm wrap-anywhere whitespace-pre-wrap">
                    {job.reason}
                  </div>
                  {job.refused && job.in_account && job.service && (
                    <p className="text-muted-foreground text-xs">{t("torrents.details.refused_in_account", { service: serviceNames[job.service] })}</p>
                  )}
                  {job.refused && !job.in_account && job.added_by === "client" && (
                    <p className="text-muted-foreground text-xs">{t("torrents.details.refused_client")}</p>
                  )}
                  {job.state === "failed" && !job.refused && job.added_by === "client" && (
                    <p className="text-muted-foreground text-xs">{t("torrents.details.failed_client")}</p>
                  )}
                  {job.retry_at != null && isRunning(job.state) && (
                    <p className="text-muted-foreground text-xs">{t("queue.error.next_try", { time: stamp(job.retry_at) })}</p>
                  )}
                </div>
              )}
              {job.notes.map((note) => (
                <p key={note} lang="en" className="flex items-start gap-2">
                  <Info className="text-muted-foreground mt-0.5 size-4 shrink-0" />
                  {note}
                </p>
              ))}
              <Progress job={job} old={old} announced />
              <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1.5">
                <Fact label={t("queue.column.status")}>
                  <JobStatus job={job} old={old} />
                </Fact>
                <Fact label={t("queue.column.size")}>{job.total_bytes > 0 ? bytes(job.total_bytes) : "–"}</Fact>
                {job.state === "downloading" && <Fact label={t("torrents.details.seeds")}>{old ? "–" : job.seeds}</Fact>}
                {job.service && job.added_by !== "library" && (
                  <Fact label={t("torrents.details.policy")}>{t(policyTitles[policyId(job.service, job.downloads ? "downloads" : "strict")])}</Fact>
                )}
                <Fact label={t("queue.column.category")}>{job.category || "–"}</Fact>
                <Fact label={t("torrents.details.added")}>{stamp(job.created_at)}</Fact>
                {job.finished_at != null && <Fact label={t("torrents.details.finished")}>{stamp(job.finished_at)}</Fact>}
                {job.path && (
                  <Fact label={t("torrents.details.folder")}>
                    <Link to={`/explorer?${new URLSearchParams({ search: `${job.path}/` })}`} className={cn(inlineLink, "font-mono text-xs")}>
                      {job.path}
                    </Link>
                  </Fact>
                )}
                <Fact label={t("explorer.details.id")}>
                  <span className="font-mono text-xs">{job.id}</span>
                </Fact>
              </dl>
              <section>
                <h3 className="text-muted-foreground mb-1.5 text-xs font-medium tracking-wide uppercase">{t("torrents.details.files")}</h3>
                {job.files.length === 0 ? (
                  <p className="text-muted-foreground">{isRunning(job.state) ? t("torrents.details.files_unknown") : t("torrents.details.files_none")}</p>
                ) : (
                  <>
                    <ul className="divide-y rounded-md border">
                      {job.files.map((file) => (
                        <li key={file.index} className="flex items-baseline justify-between gap-3 px-3 py-2">
                          <span className="min-w-0 text-xs wrap-anywhere">
                            {file.item_id ? (
                              <Link to={`/explorer?${new URLSearchParams({ item: file.item_id })}`} className="hover:underline">
                                {file.path}
                              </Link>
                            ) : (
                              <span className="text-muted-foreground">{file.path}</span>
                            )}
                          </span>
                          <span className="text-muted-foreground shrink-0 text-xs tabular-nums">{bytes(file.size_bytes)}</span>
                        </li>
                      ))}
                    </ul>
                    {job.file_count > job.files.length && (
                      <p className="text-muted-foreground mt-2 text-xs">{t("torrents.details.files_more", { count: job.file_count - job.files.length })}</p>
                    )}
                    {job.state === "completed" && job.files.some((file) => !file.item_id) && (
                      <p className="text-muted-foreground mt-2 text-xs">{t("torrents.details.files_left_out")}</p>
                    )}
                  </>
                )}
              </section>
            </>
          )}
        </div>
      </SheetContent>
    </Sheet>
  );
}

const outcomes: Record<Result["outcome"], MessageKey> = {
  added: "torrents.add.outcome.added",
  existing: "torrents.add.outcome.existing",
  refused: "torrents.add.outcome.refused",
  invalid: "torrents.add.outcome.invalid",
};

/**
 * Keeps the buttons of a dialog that scrolls in view, down to its edge below the padding. The ground is that of the
 * footer, without what scrolls below it.
 */
const inView = "sticky -bottom-4 z-10 bg-[color-mix(in_oklch,var(--popover),var(--muted))]";

/** Adds magnet links and torrent files to one account, and shows what became of each. */
function AddTorrents({ open, settings, onClose, onAdded }: { open: boolean; settings: Settings; onClose: () => void; onAdded: () => void }) {
  const { t } = useTranslation();
  const settingsRead = useSettings();
  const accounts = settings.debrid.accounts.filter((a) => a.enabled !== false);
  const categories = [...new Set([settings.sab.manual_category, ...settings.sab.categories].map((c) => c.trim()).filter(Boolean))];
  const [links, setLinks] = useState("");
  const [files, setFiles] = useState<File[]>([]);
  const [account, setAccount] = useState<string>();
  const [category, setCategory] = useState<string>();
  const [choice, setChoice] = useState<{ account?: string; policy: Policy }>();
  const input = useRef<HTMLInputElement>(null);
  const chosen = accounts.find((a) => a.id === account) ?? (accounts.length === 1 ? accounts[0] : undefined);
  const service = chosen?.service;
  // A choice holds for the account it was made for: another one can be another service, where it means something else.
  // Without one, never more than the user allowed: a download can cost a slot and quota. Real-Debrid refuses nearly
  // everything then, so there a person has to choose.
  const policy = choice && choice.account === chosen?.id ? choice.policy : service === "torbox" ? "strict" : null;
  const magnets = [...new Set(links.split("\n").map((line) => line.trim()).filter(Boolean))];
  const count = magnets.length + files.length;
  const add = useMutation({
    mutationFn: () => {
      const form = new FormData();
      form.append("account", chosen?.id ?? "");
      form.append("downloads", String(policy === "downloads"));
      const into = category ?? categories[0];
      if (into) form.append("category", into);
      // In this order, so a result is found by its place.
      if (magnets.length > 0) form.append("magnet", magnets.join("\n"));
      for (const file of files) form.append("torrent", file);
      return body(api.POST("/api/v1/torrents", { body: {} as Schemas["NewTorrents"], bodySerializer: () => form }));
    },
    onSuccess: (results) => {
      if (!results.every((r) => r.outcome === "added")) return;
      toast.success(t("torrents.add.done", { count: results.length }));
      close();
    },
    onSettled: onAdded,
  });
  const { reset } = add;
  const close = () => {
    onClose();
    setLinks("");
    setFiles([]);
    setChoice(undefined);
    reset();
  };
  const results = add.data;
  const guard = useDiscardGuard(count > 0 && !results, close);
  const ready = !!chosen && !!policy && count > 0 && count <= MAX_ADDED && !add.isPending;
  /** Back to the form with what is not in the list yet. The results come in the order of the request. */
  const back = () => {
    const open = (i: number) => {
      const result = results?.[i];
      return result?.outcome !== "added" && !(result?.outcome === "existing" && !result.error);
    };
    setLinks(magnets.filter((_, i) => open(i)).join("\n"));
    setFiles(files.filter((_, i) => open(magnets.length + i)));
    reset();
  };

  return (
    <Dialog open={open} onOpenChange={(next) => !next && !add.isPending && guard.requestClose()}>
      <DialogContent className="scroll-pb-32 sm:max-w-lg sm:scroll-pb-20">
        <DialogHeader>
          <DialogTitle>{t("torrents.add.title")}</DialogTitle>
          <DialogDescription>{results ? t("torrents.add.results") : t("torrents.add.description")}</DialogDescription>
        </DialogHeader>
        <NotRefreshed query={settingsRead} modal />
        {results ? (
          <>
            <ul className="divide-y rounded-md border">
              {results.map((result, i) => (
                <li key={i} className="flex items-start gap-3 px-3 py-2">
                  {result.outcome === "added" ? (
                    <CircleCheck className="text-success mt-0.5 size-4 shrink-0" aria-hidden />
                  ) : (
                    <CircleMinus className={cn("mt-0.5 size-4 shrink-0", result.outcome === "existing" ? "text-muted-foreground" : "text-destructive")} aria-hidden />
                  )}
                  <div className="min-w-0">
                    <p className="wrap-anywhere">{result.name ?? t("torrents.add.link", { index: i + 1 })}</p>
                    <p className="text-muted-foreground text-xs">
                      {t(outcomes[result.outcome])}
                      {result.error && (
                        <span lang="en" className="block wrap-anywhere">
                          {result.error}
                        </span>
                      )}
                    </p>
                  </div>
                </li>
              ))}
            </ul>
            <DialogFooter className={inView}>
              <Button variant="outline" onClick={back}>
                {t("torrents.add.back")}
              </Button>
              <Button onClick={close}>{t("common.close")}</Button>
            </DialogFooter>
          </>
        ) : (
          <form
            className="grid min-w-0 gap-4"
            onSubmit={(e) => {
              e.preventDefault();
              if (ready) add.mutate();
            }}
          >
            <fieldset disabled={add.isPending} className="min-w-0 space-y-4">
              <Field id="torrent-links" label={t("torrents.add.links")} hint={t("torrents.add.links_hint")}>
                <Textarea
                  id="torrent-links"
                  className="max-h-40 font-mono text-xs"
                  spellCheck={false}
                  autoCapitalize="off"
                  // The start of a magnet link. i18next-instrument-ignore-next-line
                  placeholder="magnet:?xt=urn:btih:…"
                  value={links}
                  onChange={(e) => setLinks(e.target.value)}
                />
              </Field>
              <Field id="torrent-files" group label={t("torrents.add.files")}>
                {files.length > 0 && (
                  <ul className="divide-y rounded-md border">
                    {files.map((file, i) => (
                      <li key={`${file.name}-${i}`} className="flex items-center justify-between gap-2 py-1 pr-1 pl-3">
                        <span className="min-w-0 truncate" title={file.name}>
                          {file.name}
                        </span>
                        <IconButton label={t("torrents.add.remove_file", { name: file.name })} onClick={() => setFiles(files.filter((_, j) => j !== i))}>
                          <X />
                        </IconButton>
                      </li>
                    ))}
                  </ul>
                )}
                <Button type="button" variant="outline" size="sm" onClick={() => input.current?.click()}>
                  <Upload />
                  {t("torrents.add.choose_files")}
                </Button>
                <input
                  ref={input}
                  type="file"
                  accept=".torrent,application/x-bittorrent"
                  multiple
                  hidden
                  onChange={(e) => {
                    const picked = Array.from(e.target.files ?? []);
                    e.target.value = "";
                    setFiles((before) => [...before, ...picked]);
                  }}
                />
              </Field>
              <div className="grid gap-4 sm:grid-cols-2">
                <Field id="torrent-account" label={t("torrent_clients.sheet.account")}>
                  <Select value={chosen?.id ?? ""} onValueChange={setAccount}>
                    <SelectTrigger id="torrent-account" className="w-full">
                      <SelectValue placeholder={t("torrent_clients.sheet.account_placeholder")} />
                    </SelectTrigger>
                    <SelectContent>
                      {accounts.map((a) => (
                        <SelectItem key={a.id} value={a.id ?? ""}>
                          {a.name}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </Field>
                <Field id="torrent-category" label={t("queue.column.category")}>
                  <Select value={category ?? categories[0] ?? ""} onValueChange={setCategory}>
                    <SelectTrigger id="torrent-category" className="w-full">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      {categories.map((c) => (
                        <SelectItem key={c} value={c}>
                          {c}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </Field>
              </div>
              {service && (
                <div className="space-y-2">
                  <p className="text-sm leading-none font-medium">{t("torrent_clients.sheet.policy", { service: serviceNames[service] })}</p>
                  {!policy && <p className="text-muted-foreground text-xs">{t("torrents.add.choose")}</p>}
                  <OptionCards
                    label={t("torrent_clients.sheet.policy", { service: serviceNames[service] })}
                    value={policy ?? ("" as Policy)}
                    disabled={add.isPending}
                    className="@xl:grid-cols-1"
                    options={(["strict", "downloads"] as const).map((value) => ({
                      value,
                      title: (
                        <>
                          {t(policyTitles[policyId(service, value)])}
                          {suggestedPolicy(service, false) === value && <Badge variant="secondary">{t("torrent_clients.sheet.suggested")}</Badge>}
                        </>
                      ),
                      description: t(addBlurbs[policyId(service, value)]),
                    }))}
                    onChange={(next) => setChoice({ account: chosen.id, policy: next })}
                  />
                </div>
              )}
            </fieldset>
            {count > MAX_ADDED && (
              <p role="alert" className="text-destructive text-xs">
                {t("torrents.add.too_many", { count: MAX_ADDED })}
              </p>
            )}
            {add.isError && <Failure error={add.error} />}
            <DialogFooter className={inView}>
              <Button type="button" variant="outline" disabled={add.isPending} onClick={guard.requestClose}>
                {t("common.cancel")}
              </Button>
              <Button disabled={!ready}>
                {add.isPending ? <Loader2 className="animate-spin" /> : <Plus />}
                {add.isPending && service ? t("torrents.add.asking", { service: serviceNames[service] }) : t("torrents.add.button")}
              </Button>
            </DialogFooter>
          </form>
        )}
      </DialogContent>
      {guard.dialog}
    </Dialog>
  );
}
