import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ChevronRight, CircleAlert, Copy, Info, Star, X } from "lucide-react";
import type { TFunction } from "i18next";
import { type PointerEvent, type ReactNode, memo, useId, useLayoutEffect, useRef, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { toast } from "sonner";
import { api, body, type Schemas } from "../api/client";
import { useConnection, useOutdated } from "../connection";
import { serviceNames, troubledFiles } from "../debrid";
import { useDebridAccounts, useDebridOnly, useTorrentsPaused } from "../debrid-accounts";
import { ago, bucketTime, bytes, clock, duration, fixed, lastTime, longDuration, millis, num, pct, rate, seconds, share, stamp } from "../format";
import { GetStarted } from "../get-started";
import type { MessageKey } from "../i18n";
import { parseImportReport } from "../import-report";
import { type Live, useLive } from "../live-sample";
import { Meter } from "../progress";
import { copyText, TO_TITLE, useSettings } from "../settings";
import { cn } from "@/lib/utils";
import { Alert, AlertAction, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { Empty, Failure, InfoTip, inlineLink, NotRefreshed, PageHeader, Panel, ReleaseName, Status, Swatch, type Tone, TryAgain } from "../ui";

export type Window = Schemas["Window"];
export type History = Schemas["Overview"];

const windows: Window[] = ["1h", "24h", "7d", "30d", "all"];

// The window ends each description ("…, last 24 h"), so each description is one message per window.
// `as const`: `<Trans>` needs the narrow key type, a union of every key is too complex for `tsc`.
const historyIntro = {
  "1h": "overview.history.description.hour",
  "24h": "overview.history.description.day",
  "7d": "overview.history.description.week",
  "30d": "overview.history.description.month",
  all: "overview.history.description.all",
} as const satisfies Record<Window, MessageKey>;
/** Without Usenet, Stats has no providers, workloads or rescues to send anyone to. */
const historyIntroReads = {
  "1h": "overview.history.description_reads.hour",
  "24h": "overview.history.description_reads.day",
  "7d": "overview.history.description_reads.week",
  "30d": "overview.history.description_reads.month",
  all: "overview.history.description_reads.all",
} as const satisfies Record<Window, MessageKey>;
/** Speed per bucket of a measured length ("15 min", "2 h"). */
const perUnit: Record<Window, MessageKey> = {
  "1h": "overview.activity.per_unit.hour",
  "24h": "overview.activity.per_unit.day",
  "7d": "overview.activity.per_unit.week",
  "30d": "overview.activity.per_unit.month",
  all: "overview.activity.per_unit.all",
};
const perDay: Record<Window, MessageKey> = {
  "1h": "overview.activity.per_day.hour",
  "24h": "overview.activity.per_day.day",
  "7d": "overview.activity.per_day.week",
  "30d": "overview.activity.per_day.month",
  all: "overview.activity.per_day.all",
};
const perWeek: Record<Window, MessageKey> = {
  "1h": "overview.activity.per_week.hour",
  "24h": "overview.activity.per_week.day",
  "7d": "overview.activity.per_week.week",
  "30d": "overview.activity.per_week.month",
  all: "overview.activity.per_week.all",
};

/** `label` names the workload, `aloud` reads "Playback 1.2 MB/s" and `tip` shows "1.2 MB/s playback". */
// The chart reads `aloud` and `tip` from the series it shows, which the key check cannot follow:
// t("overview.series.stream_aloud") t("overview.series.stream_tip") t("overview.series.queue_aloud")
// t("overview.series.queue_tip") t("overview.series.health_aloud") t("overview.series.health_tip")
export const series = [
  {
    key: "stream",
    bytes: "stream_bytes",
    label: "overview.series.stream",
    aloud: "overview.series.stream_aloud",
    tip: "overview.series.stream_tip",
    color: "var(--color-chart-playback)",
  },
  {
    key: "queue",
    bytes: "queue_bytes",
    label: "overview.series.queue",
    aloud: "overview.series.queue_aloud",
    tip: "overview.series.queue_tip",
    color: "var(--color-chart-imports)",
  },
  {
    key: "health",
    bytes: "health_bytes",
    label: "overview.series.health",
    aloud: "overview.series.health_aloud",
    tip: "overview.series.health_tip",
    color: "var(--color-primary)",
  },
] as const;

/** Thin lines across a bar: what came from a debrid service, where Usenet is solid. They show on a bar 2 px wide too. */
const lined = (color: string) =>
  `repeating-linear-gradient(0deg, ${color} 0 1px, color-mix(in oklab, ${color} 45%, transparent) 1px 3px)`;
// The chart reads `aloud` and `tip` from here as well:
// t("overview.sources.usenet_aloud") t("overview.sources.usenet_tip") t("overview.sources.debrid_aloud")
// t("overview.sources.debrid_tip")
const sources = [
  {
    key: "usenet",
    label: "overview.sources.usenet",
    aloud: "overview.sources.usenet_aloud",
    tip: "overview.sources.usenet_tip",
    fill: "var(--color-muted-foreground)",
  },
  {
    key: "debrid",
    label: "overview.sources.debrid",
    aloud: "overview.sources.debrid_aloud",
    tip: "overview.sources.debrid_tip",
    fill: lined("var(--color-muted-foreground)"),
  },
] as const;

export const name = (path: string) => path.split("/").pop() || path;
/** The file name, or its folder's when the file name does not contain the folder's start (obfuscated). */
export const displayName = (path: string) => {
  const parts = path.split("/").filter(Boolean);
  const file = parts.at(-1) ?? path;
  // Below the root and category folders, so the parent is a release folder.
  const folder = parts.length >= 4 ? (parts.at(-2) ?? "") : "";
  return folder && !file.toLowerCase().includes(folder.slice(0, 10).toLowerCase()) ? folder : file;
};
/** The bucket length as a measured value ("2 h", "15 min", "min" for one minute). */
const bucketUnit = (ms: number) =>
  ms >= 3_600_000 ? `${fixed(ms / 3_600_000, 2, true)} h` : ms === 60_000 ? "min" : `${fixed(ms / 60_000, 2, true)} min`;

/** The start of a chart bucket; a bucket longer than a day is a week ("Week of Oct 23, 2026"). */
export function bucketStart(t: TFunction, ts: number, bucketMs: number): string {
  const start = bucketTime(ts, bucketMs);
  return bucketMs > 86_400_000 ? t("overview.bucket.week_of", { date: start }) : start;
}

/** Metrics for one window; Overview and Stats share the cache. */
export function useHistory(span: Window) {
  return useQuery({
    queryKey: ["overview", span],
    queryFn: () => body(api.GET("/api/v1/overview", { params: { query: { window: span } } })),
    refetchInterval: 60_000,
    placeholderData: keepPreviousData,
  });
}

export function WindowPicker({ value, onChange }: { value: Window; onChange: (span: Window) => void }) {
  const { t } = useTranslation();
  return (
    <ToggleGroup type="single" variant="outline" aria-label={t("overview.window.label")} value={value} onValueChange={(v) => v && onChange(v as Window)}>
      {windows.map((w) => (
        <ToggleGroupItem key={w} value={w} className="data-[state=on]:bg-primary/15 data-[state=on]:text-primary px-3">
          {/* The other windows are a number and a unit symbol ("24 h", "7 d"). */}
          {w === "all" ? t("overview.window.all") : w.replace(/(\d+)/, "$1 ")}
        </ToggleGroupItem>
      ))}
    </ToggleGroup>
  );
}

export function WriterError({ error }: { error?: string | null }) {
  if (!error) return null;
  return (
    <Alert variant="destructive" className="mb-6">
      <CircleAlert />
      <AlertDescription>
        {/* The server writes the error. */}
        <Trans i18nKey="overview.writer_error" values={{ error }} components={{ error: <span lang="en" /> }} />
      </AlertDescription>
    </Alert>
  );
}

export function Overview() {
  const { t } = useTranslation();
  const [span, setSpan] = useState<Window>("24h");
  const [starNoticeDismissed, setStarNoticeDismissed] = useState(
    () => localStorage.getItem("infinidysk.dismissed-github-star-notice") === "true",
  );
  // Kept fresh by the `live` server-sent event; the request only fills the first paint.
  const live = useLive();
  const history = useHistory(span);
  const debridOnly = useDebridOnly();
  const statsLink = <Link to="/stats" className="text-foreground relative underline underline-offset-2 after:absolute after:-inset-y-1 after:inset-x-0" />;

  return (
    <>
      <PageHeader title={t("overview.title")} />
      {!starNoticeDismissed && (
        <Alert className="mb-6">
          <Star className="text-primary" />
          <AlertTitle>{t("overview.star.title")}</AlertTitle>
          <AlertAction>
            <Button
              variant="ghost"
              size="icon-sm"
              aria-label={t("overview.star.dismiss")}
              onClick={() => {
                localStorage.setItem("infinidysk.dismissed-github-star-notice", "true");
                setStarNoticeDismissed(true);
              }}
            >
              <X />
            </Button>
          </AlertAction>
          <AlertDescription className="flex flex-wrap items-center gap-x-3 gap-y-2">
            <span>{t("overview.star.description")}</span>
            <Button asChild size="sm" variant="outline">
              <a href="https://github.com/infinidysk/infinidysk" target="_blank" rel="noreferrer">
                <Star /> {t("overview.star.action")}
              </a>
            </Button>
          </AlertDescription>
        </Alert>
      )}
      <Imported />
      <Leftovers />
      <WriterError error={live.data?.writer_error ?? history.data?.writer_error} />
      <Attention live={live.data} />
      <GetStarted empty={history.data?.catalogue.files === 0 && history.data.lifetime.imports === 0} />
      <div className="space-y-6">
        {live.isPending ? (
          <Card title={t("overview.now.title")}>
            <TilesSkeleton n={5} flush />
          </Card>
        ) : !live.data ? (
          <Failure error={live.error} />
        ) : (
          <Now live={live.data} />
        )}
        <section className="space-y-6">
          <div className="flex flex-wrap items-end justify-between gap-3">
            <div>
              <h2 className="font-medium">{t("overview.history.title")}</h2>
              <p className="text-muted-foreground text-xs">
                {debridOnly ? (
                  <Trans i18nKey={historyIntroReads[span]} components={{ stats: statsLink }} />
                ) : (
                  <Trans i18nKey={historyIntro[span]} components={{ stats: statsLink }} />
                )}
              </p>
            </div>
            <WindowPicker value={span} onChange={setSpan} />
          </div>
          {history.isPending ? (
            <>
              <Card sub title={t("overview.activity.title")}>
                <Skeleton style={{ height: HEIGHT }} />
              </Card>
              <TilesSkeleton n={6} tall />
            </>
          ) : !history.data ? (
            <Failure error={history.error} />
          ) : (
            <>
              <NotRefreshed query={history} />
              <Windowed history={history.data} span={span} />
            </>
          )}
        </section>
        {history.data && <Reads reads={history.data.reads} />}
      </div>
    </>
  );
}

function FirstByteTip() {
  const { t } = useTranslation();
  return <InfoTip label={t("overview.first_byte.about")}>{t("overview.first_byte.tip")}</InfoTip>;
}

const unknownChecks = {
  health: "overview.attention.unknown.health",
  queue: "overview.attention.unknown.queue",
  mount: "overview.attention.unknown.mount",
  arrs: "overview.attention.unknown.arrs",
  debrid: "overview.attention.unknown.debrid",
  torrents: "overview.attention.unknown.torrents",
} as const satisfies Record<string, MessageKey>;

/** What needs a decision now; each row links to where it is fixed. Renders nothing when all is well. */
function Attention({ live }: { live?: Live }) {
  const { t } = useTranslation();
  const { state } = useConnection();
  const outdated = useOutdated();
  const checks = {
    health: useQuery({ queryKey: ["health", "summary"], queryFn: () => body(api.GET("/api/v1/health/summary")) }),
    queue: useQuery({ queryKey: ["queue", "paused"], queryFn: () => body(api.GET("/api/v1/queue/paused")) }),
    mount: useQuery({ queryKey: ["status"], queryFn: () => body(api.GET("/api/v1/status")) }),
    arrs: useQuery({ queryKey: ["arr-status"], queryFn: () => body(api.GET("/api/v1/arr/status")), refetchInterval: 30_000 }),
    // Neither runs on an install that uses no torrents.
    debrid: useDebridAccounts(),
    torrents: useTorrentsPaused(),
  };
  const summary = checks.health.data;
  const paused = checks.queue.data?.paused;
  const status = checks.mount.data;
  const arr = checks.arrs.data;
  const settings = useSettings().data?.settings;
  const accounts = checks.debrid;
  const torrentsPaused = checks.torrents.data?.paused;
  // The notices about the Arrs are on both tabs. Without Usenet, the first one has nothing else to show.
  const queuePage = useDebridOnly() ? "/queue/torrents" : "/queue";
  const actionNeeded = summary?.find((s) => s.state === "action_needed")?.files ?? 0;
  const arrIssues = arr?.instances.reduce((n, i) => n + i.queue_issues.filter((issue) => issue.kind === "download").length, 0) ?? 0;
  const partialQueues =
    arr?.instances.flatMap((i) => i.queue_issues.flatMap((issue) => (issue.kind === "partial_queue" ? [{ name: i.name, total: issue.total }] : []))) ?? [];
  // The countdown of a pause is only true while samples arrive.
  const down = outdated ? [] : (live?.providers.filter((p) => p.open_for_ms != null) ?? []);
  // Without an answer nobody knows whether all is well, so the list says what it could not check. An earlier answer is no
  // proof either, but while the whole server is away the page notice speaks for those.
  const unknown = (Object.keys(checks) as (keyof typeof checks)[]).filter((id) => checks[id].isError && (!checks[id].data || state !== "lost"));
  const items: { id: string; to: string; tone: Tone; text: ReactNode }[] = [];
  // One row for an account, however many files it holds.
  const troubled = troubledFiles(accounts.data);
  for (const a of accounts.data ?? []) {
    const { name, files: count } = a;
    const text =
      a.state === "removed"
        ? t("overview.attention.debrid_removed", { service: serviceNames[a.service], count })
        : a.state === "unauthorized"
          ? count > 0
            ? t("overview.attention.debrid_token_files", { name, count })
            : t("overview.attention.debrid_token", { name })
          : a.state === "plan"
            ? count > 0
              ? t("overview.attention.debrid_plan", { name, count })
              : t("overview.attention.debrid_no_access", { name })
            : // The first look after a start takes a moment. Only one without an answer is a problem.
              a.state === "checking" && a.unanswered
              ? count > 0
                ? t("overview.attention.debrid_checking", { name, count })
                : t("overview.attention.debrid_no_answer", { name })
              : null;
    if (text) items.push({ id: `debrid-${a.id}`, to: "/settings/debrid", tone: "destructive", text });
  }
  if (actionNeeded > 0) items.push({ id: "action-needed", to: "/health", tone: "warning", text: t("overview.attention.action_needed", { count: actionNeeded }) });
  if (troubled > 0) items.push({ id: "torrent-files", to: "/health", tone: "warning", text: t("overview.attention.torrent_files", { count: troubled }) });
  if (arrIssues > 0) items.push({ id: "arr-issues", to: `${queuePage}#arr-issues`, tone: "warning", text: t("overview.attention.arr_needs_you", { count: arrIssues }) });
  for (const q of partialQueues) {
    items.push({
      id: `partial-${q.name}`,
      to: queuePage,
      tone: "warning",
      text: q.total != null ? t("overview.attention.queue_too_long", { name: q.name }) : t("overview.attention.queue_maybe_too_long", { name: q.name }),
    });
  }
  for (const p of down) {
    items.push({
      id: `paused-${p.key}`,
      to: "/settings/providers",
      tone: "destructive",
      text: t("overview.attention.provider_paused", { name: p.name, seconds: fixed(Math.ceil((p.open_for_ms ?? 0) / 1000)) }),
    });
  }
  if (paused) items.push({ id: "queue-paused", to: "/queue", tone: "warning", text: t("overview.attention.queue_paused") });
  if (torrentsPaused) items.push({ id: "torrents-paused", to: "/queue/torrents", tone: "warning", text: t("overview.attention.torrents_paused") });
  if (status?.mount.enabled && !status.mount.mounted) {
    const reason = status.mount.reason;
    items.push({
      id: "not-mounted",
      to: "/system",
      tone: "warning",
      // The server writes the reason.
      text: reason ? (
        <Trans i18nKey="overview.attention.not_mounted_reason" values={{ reason }} components={{ reason: <span lang="en" /> }} />
      ) : (
        t("overview.attention.not_mounted")
      ),
    });
  }
  if (status?.backup_warning) {
    items.push({ id: "backup", to: "/settings/backups", tone: "warning", text: <span lang="en">{status.backup_warning}</span> });
  }
  // Only once the settings say so: a failed read is no reason to send anyone there.
  const empty = !!settings && settings.providers.length === 0 && settings.debrid.accounts.length === 0;
  if (items.length === 0 && unknown.length === 0) return empty ? <Start /> : null;
  return (
    <>
      {empty && <Start />}
      <section aria-labelledby="attention" className="mb-6">
        <h2 id="attention" className="sr-only">
          {t("overview.attention.title")}
        </h2>
        <ul className="bg-card divide-y rounded-lg border">
          {items.map((item) => (
            <li key={item.id}>
              <Link
                to={item.to}
                state={item.to.startsWith("/settings/") ? TO_TITLE : undefined}
                className="hover:bg-muted/50 flex items-center gap-3 px-4 py-2.5"
              >
                <Status tone={item.tone} className="min-w-0 flex-1 whitespace-normal">
                  <span>{item.text}</span>
                </Status>
                <ChevronRight className="text-muted-foreground size-4 shrink-0" aria-hidden />
              </Link>
            </li>
          ))}
          {unknown.map((id) => (
            <li key={id} className="flex flex-wrap items-center gap-x-3 gap-y-1 px-4 py-2">
              <Status tone="muted" className="min-w-0 flex-1 whitespace-normal">
                <span>
                  {t(unknownChecks[id])}
                  {checks[id].data && (
                    <>
                      {" "}
                      <span className="text-muted-foreground text-xs tabular-nums">{t("connection.last_update", { time: lastTime(checks[id].dataUpdatedAt) })}</span>
                    </>
                  )}
                </span>
              </Status>
              <TryAgain query={checks[id]} size="sm" />
            </li>
          ))}
        </ul>
      </section>
    </>
  );
}

/** A new install plays nothing yet. Either source is enough, and both work side by side. */
function Start() {
  const { t } = useTranslation();
  return (
    <section aria-labelledby="start" className="mb-6 rounded-lg border border-dashed px-6 py-8 text-center">
      <h2 id="start" className="font-medium">
        {t("overview.start.title")}
      </h2>
      <p className="text-muted-foreground mx-auto mt-1 max-w-prose text-pretty">{t("overview.start.description")}</p>
      <div className="mt-4 flex flex-wrap justify-center gap-2">
        <Button variant="outline" asChild>
          <Link to="/settings/providers" state={TO_TITLE}>
            {t("overview.start.usenet")}
          </Link>
        </Button>
        <Button variant="outline" asChild>
          <Link to="/settings/debrid" state={TO_TITLE}>
            {t("overview.start.debrid")}
          </Link>
        </Button>
      </div>
    </section>
  );
}

/** Once, after the upgrade from C#: what was carried over and what was left behind. */
function Imported() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const report = useQuery({ queryKey: ["upgrade", "report"], queryFn: () => body(api.GET("/api/v1/upgrade/report")) });
  const [open, setOpen] = useState(false);
  const seen = useMutation({
    mutationFn: () => body(api.POST("/api/v1/upgrade/report/seen")),
    onSuccess: () => client.invalidateQueries({ queryKey: ["upgrade", "report"] }),
  });
  const text = report.data?.report;
  if (!text || report.data?.seen) return null;
  return (
    <Alert className="mb-6">
      <Info />
      <AlertTitle>{t("overview.upgrade.completed_title")}</AlertTitle>
      <AlertDescription>
        {t("overview.upgrade.completed_description")}
        <div className="mt-2 flex gap-2">
          <Button size="sm" variant="outline" onClick={() => setOpen(true)}>
            {t("overview.upgrade.view_report")}
          </Button>
          <Button size="sm" variant="ghost" disabled={seen.isPending} onClick={() => seen.mutate()}>
            {t("overview.upgrade.dismiss")}
          </Button>
        </div>
      </AlertDescription>
      <ImportReportDialog text={text} open={open} onOpenChange={setOpen}>
        <Button onClick={() => seen.mutate(undefined, { onSuccess: () => setOpen(false) })} disabled={seen.isPending}>
          {t("overview.upgrade.done")}
        </Button>
      </ImportReportDialog>
    </Alert>
  );
}

/** After the upgrade: the 1.x data still on disk. Measuring it is left to System. */
function Leftovers() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const view = useQuery({
    queryKey: ["upgrade", "leftovers"],
    queryFn: () => body(api.GET("/api/v1/upgrade/leftovers")),
    // `in_use` clears at a restart, which no live event reports, so poll until it does.
    refetchInterval: (q) => (q.state.data?.in_use ? 30_000 : false),
  }).data;
  const report = useQuery({ queryKey: ["upgrade", "report"], queryFn: () => body(api.GET("/api/v1/upgrade/report")) }).data?.report;
  const [open, setOpen] = useState(false);
  const dismiss = useMutation({
    mutationFn: () => body(api.POST("/api/v1/upgrade/leftovers/dismiss")),
    onSuccess: () => client.invalidateQueries({ queryKey: ["upgrade", "leftovers"] }),
  });
  if (!view?.imported || !view.present || view.in_use || view.dismissed) return null;
  return (
    <Alert className="mb-6">
      <Info />
      <AlertTitle>{t("overview.upgrade.leftovers_title")}</AlertTitle>
      <AlertDescription>
        {t("overview.upgrade.leftovers_description")}
        <div className="mt-2 flex flex-wrap gap-2">
          <Button asChild size="sm" variant="outline">
            <Link to="/system">{t("overview.upgrade.view_on_system")}</Link>
          </Button>
          {report && (
            <Button size="sm" variant="outline" onClick={() => setOpen(true)}>
              {t("overview.upgrade.view_import_report")}
            </Button>
          )}
          <Button size="sm" variant="ghost" disabled={dismiss.isPending} onClick={() => dismiss.mutate()}>
            {t("overview.upgrade.dismiss")}
          </Button>
        </div>
      </AlertDescription>
      {report && <ImportReportDialog text={report} open={open} onOpenChange={setOpen} />}
    </Alert>
  );
}

const reportCounts: Record<"directories" | "files" | "nzbs" | "history" | "queued", MessageKey> = {
  directories: "overview.import_report.count.directories",
  files: "overview.import_report.count.files",
  nzbs: "overview.import_report.count.nzbs",
  history: "overview.import_report.count.history",
  queued: "overview.import_report.count.queued",
};

/** A collapsible group in the import report, with a meta-label trigger. */
function ReportGroup({ title, count, defaultOpen, children }: { title: ReactNode; count?: number; defaultOpen?: boolean; children: ReactNode }) {
  return (
    <Collapsible defaultOpen={defaultOpen} className="group/report">
      <CollapsibleTrigger className="hover:text-foreground relative flex w-full items-start gap-2 rounded-sm py-1 text-left">
        <ChevronRight className="text-muted-foreground mt-0.5 size-3.5 shrink-0 transition-transform group-data-[state=open]/report:rotate-90" aria-hidden />
        <span className="min-w-0 flex-1">{title}</span>
        {count !== undefined && <span className="text-muted-foreground tabular-nums">{num(count)}</span>}
      </CollapsibleTrigger>
      <CollapsibleContent className="pt-1 pb-2 pl-5.5">{children}</CollapsibleContent>
    </Collapsible>
  );
}

export function ImportReportDialog({
  text,
  open,
  onOpenChange,
  children,
}: {
  text: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  children?: ReactNode;
}) {
  const { t } = useTranslation();
  const parsed = parseImportReport(text);
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-3xl">
        <DialogHeader>
          <DialogTitle>{t("overview.import_report.title")}</DialogTitle>
          <DialogDescription>{t("overview.import_report.summary")}</DialogDescription>
        </DialogHeader>
        {parsed && (
          <>
            <Tiles tiles={(["directories", "files", "nzbs", "history", "queued"] as const).map((id) => [t(reportCounts[id]), num(parsed.counts[id])])} />
            {parsed.other.length > 0 && (
              <div lang="en" className="space-y-1 break-words">
                {parsed.other.map((line, i) => (
                  <p key={i}>{line}</p>
                ))}
              </div>
            )}
            {parsed.notes.length > 0 && (
              <section>
                <h3 className="text-muted-foreground mb-1 text-xs font-medium tracking-wide uppercase">{t("overview.import_report.notes")}</h3>
                <ul lang="en" className="list-disc space-y-1 pl-5 break-words marker:text-muted-foreground">
                  {parsed.notes.map((note, i) => (
                    <li key={i}>{note}</li>
                  ))}
                </ul>
              </section>
            )}
            {/* Text the parser does not read (above) may say what was left behind, so only a report with none claims nothing was. */}
            {(parsed.nothingLeftBehind || parsed.skipped.length > 0 || parsed.omitted.length > 0) && (
              <section>
                <h3 className="text-muted-foreground mb-1 text-xs font-medium tracking-wide uppercase">{t("overview.import_report.not_carried_over")}</h3>
                {parsed.nothingLeftBehind ? (
                  <p className="text-muted-foreground">{t("overview.import_report.nothing_left_behind")}</p>
                ) : (
                  <div className="divide-y">
                    {parsed.skipped.map((group, i) => (
                      <ReportGroup key={i} title={<span lang="en" className="break-words">{group.reason}</span>} count={group.count}>
                        <ul className="max-h-48 space-y-0.5 overflow-auto font-mono text-xs break-all">
                          {group.paths.map((path, j) => (
                            <li key={j}>{path}</li>
                          ))}
                        </ul>
                      </ReportGroup>
                    ))}
                    {parsed.omitted.length > 0 && (
                      <ReportGroup title={t("overview.import_report.queued_jobs")} count={parsed.omitted.length}>
                        <ul lang="en" className="max-h-48 space-y-0.5 overflow-auto font-mono text-xs break-all">
                          {parsed.omitted.map((line, j) => (
                            <li key={j}>{line}</li>
                          ))}
                        </ul>
                      </ReportGroup>
                    )}
                  </div>
                )}
              </section>
            )}
          </>
        )}
        {/* The importer cannot see the old rclone command, so the report always says when this matters. */}
        <Alert>
          <Info />
          <AlertDescription>
            <Trans
              i18nKey="overview.import_report.file_dates"
              components={{ code: <code />, settings_link: <Link to="/settings/mount#mount-epoch-times" className={inlineLink} /> }}
            />
          </AlertDescription>
        </Alert>
        {/* The server writes the report, and users paste it into support issues. Unparsed, it is all there is. */}
        {parsed ? (
          <ReportGroup title={<span className="text-muted-foreground text-xs font-medium tracking-wide uppercase">{t("overview.import_report.full_report")}</span>}>
            <RawReport text={text} />
          </ReportGroup>
        ) : (
          <RawReport text={text} />
        )}
        {/* DESIGN.md › Code, logs and long text: users paste this report into support issues, so it offers Copy. */}
        <DialogFooter>
          <Button
            variant="outline"
            onClick={() =>
              void copyText(text)
                .then(() => toast.success(t("overview.import_report.copied")))
                .catch((e: Error) => toast.error(e.message))
            }
          >
            <Copy />
            {t("overview.import_report.copy")}
          </Button>
          {children}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function RawReport({ text }: { text: string }) {
  return (
    <pre lang="en" className="bg-muted/50 max-h-[60vh] overflow-auto rounded-md border p-3 font-mono text-xs whitespace-pre-wrap">
      {text}
    </pre>
  );
}

export function Card({ title, description, action, children, sub }: { title: ReactNode; description?: ReactNode; action?: ReactNode; children: ReactNode; sub?: boolean }) {
  const Heading = sub ? "h3" : "h2";
  return (
    <section className="bg-card rounded-lg border p-5">
      <div className="mb-4 flex flex-wrap items-start gap-x-6 gap-y-3">
        <div className="min-w-0 flex-1 basis-48">
          <Heading className="font-medium">{title}</Heading>
          {description && <p className="text-muted-foreground mt-0.5 text-xs">{description}</p>}
        </div>
        {action}
      </div>
      {children}
    </section>
  );
}

// The 5-tile grid stretches its last tile so no row ends in an empty cell.
const grids: Record<number, string> = {
  2: "grid-cols-2",
  3: "grid-cols-2 sm:grid-cols-3 [&>:last-child]:col-span-2 sm:[&>:last-child]:col-span-1",
  4: "grid-cols-2 sm:grid-cols-4",
  5: "grid-cols-2 sm:grid-cols-3 lg:grid-cols-5 [&>:last-child]:col-span-2 lg:[&>:last-child]:col-span-1",
  6: "grid-cols-2 sm:grid-cols-3 lg:grid-cols-6",
};

/** Placeholder for `Tiles` with the same footprint; `tall` leaves room for sparklines. */
function TilesSkeleton({ n, tall, flush }: { n: number; tall?: boolean; flush?: boolean }) {
  return (
    <div className={cn("bg-border grid gap-px overflow-hidden", !flush && "rounded-lg border", grids[n])} aria-busy="true">
      {Array.from({ length: n }, (_, i) => (
        <div key={i} className={cn("bg-card space-y-2 p-3", tall ? "h-29" : "h-21")}>
          <Skeleton className="h-3 w-16" />
          <Skeleton className="h-6 w-20" />
        </div>
      ))}
    </div>
  );
}

/** A label, its value, and an optional hint and sparkline. */
type Tile = [ReactNode, ReactNode, ReactNode?, ReactNode?];
const present = (tiles: (Tile | false)[]) => tiles.filter((tile) => tile !== false);

/** `flush` drops the outer border for tiles inside a card, which is already raised. `old` mutes values that were true a while ago. */
export function Tiles({ tiles, flush, old }: { tiles: Tile[]; flush?: boolean; old?: boolean }) {
  return (
    <dl className={cn("bg-border grid gap-px overflow-hidden", !flush && "rounded-lg border", grids[tiles.length])}>
      {tiles.map(([label, value, hint, spark], i) => (
        <div key={i} className="bg-card flex min-w-0 flex-col p-3">
          <dt className="text-muted-foreground text-xs">{label}</dt>
          <dd className={cn("mt-0.5 font-mono text-lg font-medium tabular-nums", old && "text-muted-foreground")}>{value}</dd>
          {hint && <dd className="text-muted-foreground text-xs">{hint}</dd>}
          {spark && <dd className="mt-auto pt-2">{spark}</dd>}
        </div>
      ))}
    </dl>
  );
}

function Now({ live }: { live: Live }) {
  const { t } = useTranslation();
  const { at } = useConnection();
  const old = useOutdated();
  const accounts = useDebridAccounts().data ?? [];
  const debridOnly = useDebridOnly();
  const failures = live.failures_minute + live.debrid_failures_minute;
  const nearCap = live.article_cap > 0 && live.article_bytes >= live.article_cap * 0.9;
  // The same count as the sidebar's "Connections": busy ones, with the warm ones after them.
  const busy = live.providers.reduce((n, p) => n + p.active, 0);
  // `live` and `active` are sampled separately and can briefly disagree.
  const warm = live.providers.reduce((n, p) => n + Math.max(0, p.live - p.active), 0);
  return (
    <Card
      title={
        <Status tone={live.reads.length > 0 && !old ? "success" : "muted"}>
          {old ? (
            <span>
              <Trans
                i18nKey="connection.last_known"
                values={{ time: lastTime(at) }}
                components={{ time: <span className="text-muted-foreground font-normal tabular-nums" /> }}
              />
            </span>
          ) : (
            <span>{t("overview.now.title")}</span>
          )}
        </Status>
      }
    >
      <Tiles
        flush
        old={old}
        // Connections, requests for articles and their memory stay at zero without Usenet, so they say nothing there.
        tiles={present([
          [
            // It counts open files: a paused player keeps one open at 0 B/s.
            t("overview.now.open_files"),
            num(live.reads.length),
            !debridOnly && <>
              {t("overview.now.busy_connections", { count: busy })}
              {warm > 0 && (
                <span className="block whitespace-nowrap sm:inline">
                  <span className="hidden sm:inline"> · </span>
                  {t("overview.now.warm", { count: warm })} <InfoTip label={t("overview.now.warm_about")}>{t("overview.now.warm_tip")}</InfoTip>
                </span>
              )}
            </>,
          ],
          // A count or a size per minute: "/ min" is a unit symbol.
          !debridOnly && [t("overview.now.requests"), old ? "–" : fixed(live.requests_minute / 60, 1), !old && `${num(live.requests_minute)} / min`],
          [t("overview.now.throughput"), old ? "–" : rate(live.read_bps), !old && `${bytes(live.read_minute)} / min`],
          accounts.length > 0 && [t("overview.now.from_debrid"), old ? "–" : rate(live.debrid_bps), !old && `${bytes(live.debrid_minute)} / min`],
          !debridOnly && [
            t("overview.now.article_memory"),
            <span className={cn(nearCap && !old && "text-warning-text")}>{bytes(live.article_bytes)}</span>,
            live.article_cap > 0 ? t("overview.now.article_cap", { size: bytes(live.article_cap) }) : undefined,
          ],
          [
            t("overview.now.fetch_errors"),
            old ? "–" : <span className={cn(failures > 0 && "text-destructive")}>{num(failures)}</span>,
            t("overview.now.fetch_errors_hint"),
          ],
        ])}
      />
      {live.reads.length === 0 ? (
        <p className="text-muted-foreground mt-4 border-t pt-4">{t("overview.now.empty")}</p>
      ) : (
        <Table className="mt-4">
          <TableHeader>
            <TableRow>
              <TableHead>{t("overview.reads.file")}</TableHead>
              <TableHead className="hidden w-40 md:table-cell">{t("overview.now.position")}</TableHead>
              <TableHead className="text-right">{t("overview.now.rate")}</TableHead>
              <TableHead className="hidden text-right sm:table-cell">
                {t("overview.first_byte.label")} <FirstByteTip />
              </TableHead>
              <TableHead className="hidden text-right sm:table-cell">{t("overview.reads.stalls")}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {live.reads.map((r) => (
              <TableRow key={r.id}>
                <TableCell className="w-full max-w-0">
                  <div className="truncate font-medium" title={r.path}>
                    <ReleaseName name={displayName(r.path)} />
                  </div>
                  <div className="text-muted-foreground text-xs whitespace-normal wrap-anywhere">
                    {r.delivery === "fuse" ? "FUSE" : "WebDAV"} · <Client client={r.client} /> · {t("overview.now.opened", { ago: ago(r.opened_at) })}
                  </div>
                  {r.hosted ? <HostedSource hosted={r.hosted} accounts={accounts} /> : <Sources sources={r.sources} old={old} />}
                </TableCell>
                <TableCell className="hidden md:table-cell">
                  <div className="flex items-center gap-2">
                    <Meter className="w-28 flex-none" value={r.size > 0 ? (r.position / r.size) * 100 : 0} />
                    <span className="text-muted-foreground w-9 text-right text-xs tabular-nums">
                      {pct(r.size > 0 ? Math.floor((r.position / r.size) * 100) : 0)}
                    </span>
                  </div>
                </TableCell>
                <TableCell className="text-right tabular-nums">{old ? "–" : rate(r.bps)}</TableCell>
                <TableCell className="hidden text-right tabular-nums sm:table-cell">{r.first_byte_ms == null ? "–" : millis(r.first_byte_ms)}</TableCell>
                <TableCell className={cn("hidden text-right tabular-nums sm:table-cell", r.stalls > 0 && "text-warning-text")}>
                  {stallText(r.stalls, r.stall_ms)}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      )}
    </Card>
  );
}

/** Which debrid account serves a read. It serves all of it, so there is no share to tell. */
function HostedSource({ hosted, accounts }: { hosted: Schemas["LiveHosted"]; accounts: Schemas["DebridAccountView"][] }) {
  const service = hosted.service in serviceNames ? serviceNames[hosted.service as Schemas["DebridService"]] : hosted.service;
  const name = accounts.find((a) => a.id === hosted.account)?.name;
  return <div className="mt-0.5 text-xs">{name && name !== service ? `${name} (${service})` : service}</div>;
}

/** Which providers fetched a read's articles: share of articles and their current rate. */
function Sources({ sources, old }: { sources: Schemas["LiveSource"][]; old: boolean }) {
  const { t } = useTranslation();
  const total = sources.reduce((n, s) => n + s.articles, 0);
  if (total === 0) return null;
  return (
    <div className="mt-0.5 flex flex-wrap gap-x-3 text-xs">
      {sources.map((s, i) => (
        <span key={i} className="whitespace-nowrap" title={t("overview.now.source_articles", { count: s.articles, size: bytes(s.bytes) })}>
          {s.name || t("overview.now.unknown_provider")}{" "}
          <span className="text-muted-foreground tabular-nums">
            {s.articles < total && s.articles / total > 0.99 ? `>${pct(99)}` : share(s.articles, total)}
            {s.bps > 0 && !old && ` · ${rate(s.bps)}`}
          </span>
        </span>
      ))}
    </div>
  );
}

// Memoised so the `live` tick every 2 s does not redraw the history.
const Windowed = memo(function Windowed({ history: h, span }: { history: History; span: Window }) {
  const { t } = useTranslation();
  const totals = h.totals;
  const p = h.points;
  const debridOnly = useDebridOnly();
  // Torrents and their files count here like NZBs and theirs.
  const hosted = (key: keyof Point["debrid"]) => p.reduce((n, x) => n + x.debrid[key], 0);
  const unhealthy = totals.unhealthy + hosted("unhealthy");
  const inconclusive = totals.inconclusive + hosted("inconclusive");
  const checks = totals.healthy + totals.unhealthy + totals.inconclusive + hosted("checks");
  const nzbs = totals.imports + totals.import_failures;
  const torrents = hosted("imports");
  const failed = totals.import_failures + hosted("import_failures");
  // Health checks and backup providers miss by design; playback misses are the ones a viewer feels.
  const play = h.workloads.find((w) => w.workload === "stream");
  const trend = (values: number[], color: string, opts: { max?: number; bars?: boolean } = {}) => (
    <Spark values={values} color={color} {...opts} className="h-6 w-full" />
  );
  const ratio = (part: number, whole: number) => (whole > 0 ? part / whole : 0);
  return (
    <>
      <Activity history={h} span={span} debridOnly={debridOnly} />
      <Tiles
        // Without Usenet there are no articles to miss or to cache.
        tiles={present([
          [
            t("overview.totals.reads"),
            num(totals.reads),
            totals.first_byte_ms_avg == null
              ? t("overview.totals.none_finished")
              : t("overview.totals.first_byte_avg", { time: millis(totals.first_byte_ms_avg) }),
            trend(p.map((x) => x.reads), "var(--color-primary)", { bars: true }),
          ],
          [
            t("overview.reads.stalls"),
            <span className={cn(totals.stalls > 0 && "text-warning-text")}>{num(totals.stalls)}</span>,
            totals.read_ms > 0
              ? t("overview.totals.stall_time", {
                  // Totals grow to hours over long windows; below a minute the tenths still matter.
                  time: totals.stall_ms < 60_000 ? seconds(totals.stall_ms) : longDuration(totals.stall_ms),
                  share: share(totals.stall_ms, totals.read_ms),
                })
              : t("overview.totals.seeks", { count: totals.seeks }),
            trend(p.map((x) => x.stalls), "var(--color-warning)", { bars: true }),
          ],
          !debridOnly && [
            <span className="inline-flex items-center gap-1">
              {t("overview.totals.misses")}
              <InfoTip label={t("overview.totals.misses_about")}>{t("overview.totals.misses_tip")}</InfoTip>
            </span>,
            share(play?.missing ?? 0, play?.requests ?? 0),
            t("overview.totals.misses_hint", { missing: play?.missing ?? 0, count: play?.requests ?? 0 }),
          ],
          [
            t("overview.totals.imports"),
            num(totals.imports + torrents),
            [
              // A torrent has no time here: most of it is the service's.
              nzbs > 0 && torrents === 0 && t("overview.totals.import_avg", { time: duration(Math.round(totals.import_ms / nzbs / 1000)) }),
              nzbs > 0 && torrents > 0 && t("overview.totals.torrents", { count: torrents }),
              failed > 0 && t("overview.totals.import_failed", { count: failed }),
              totals.import_retries > 0 && t("overview.totals.import_retried", { count: totals.import_retries }),
              failed === 0 && totals.import_retries === 0 && t("overview.totals.imported", { size: bytes(totals.import_bytes + hosted("import_bytes")) }),
            ]
              .filter(Boolean)
              .join(" · "),
            trend(p.map((x) => x.imports + x.import_failures + x.debrid.imports + x.debrid.import_failures), "var(--color-chart-imports)", { bars: true }),
          ],
          [
            t("overview.totals.checks"),
            num(checks),
            checks > 0
              ? [
                  t("overview.totals.unhealthy", { count: unhealthy }),
                  inconclusive > 0 && t("overview.totals.inconclusive", { count: inconclusive }),
                  !debridOnly && t("overview.totals.repaired", { count: totals.repaired }),
                ]
                  .filter(Boolean)
                  .join(" · ")
              : t("overview.totals.none_run"),
            trend(p.map((x) => x.checks + x.debrid.checks), "var(--color-primary)", { bars: true }),
          ],
          !debridOnly && [
            t("overview.totals.cache"),
            share(totals.cache_hits, totals.cache_hits + totals.cache_misses),
            t("overview.totals.cache_hint"),
            trend(p.map((x) => ratio(x.cache_hits, x.cache_hits + x.cache_misses)), "var(--color-primary)", { max: 1 }),
          ],
        ])}
      />
    </>
  );
});

/** Room above the top gridline for its value, the bars, the gap and the error lane, px. */
const LABEL = 16;
const BARS = 148;
const GAP = 6;
const LANE = 12;
const HEIGHT = LABEL + BARS + GAP + LANE;

/** The smallest round number at or above `v`: 1, 1.2, 1.5, 2, 2.5, 3, 4, 5, 6 or 8 times a power of ten. */
const nice = (v: number) => {
  const p = 10 ** Math.floor(Math.log10(v));
  return p * ([1, 1.2, 1.5, 2, 2.5, 3, 4, 5, 6, 8].find((m) => m * p >= v) ?? 10);
};

type Point = History["points"][number];

/** The swatch of a fill: a small bar, since a dot would not show its lines. */
const bar = "h-3.5 rounded-[1px]";

/** What came in a bucket for one use from one source. The points name the uses of both alike. */
const part = (p: Point, source: (typeof sources)[number], s: (typeof series)[number]) => (source.key === "usenet" ? p : p.debrid)[s.bytes];
const from = (p: Point, source: (typeof sources)[number]) => series.reduce((n, s) => n + part(p, source, s), 0);
const errorsOf = (p: Point, of: readonly (typeof sources)[number][]) => of.reduce((n, s) => n + (s.key === "usenet" ? p : p.debrid).errors, 0);

const Activity = memo(function Activity({ history: h, span, debridOnly }: { history: History; span: Window; debridOnly: boolean }) {
  const { t } = useTranslation();
  const [hover, setHover] = useState<number | null>(null);
  const [hidden, setHidden] = useState<ReadonlySet<string>>(new Set());
  const points = h.points;
  const totals = h.totals;
  const description =
    h.bucket_ms > 86_400_000
      ? t(perWeek[span])
      : h.bucket_ms === 86_400_000
        ? t(perDay[span])
        : t(perUnit[span], { unit: bucketUnit(h.bucket_ms) });
  const start = (ts: number) => bucketStart(t, ts, h.bucket_ms);
  const n = Math.max(points.length, 1);
  const last = points.length - 1;
  // The last bucket is still filling, so its rates cover only the time it has run.
  const secs = (i: number) => (i === last ? Math.min(h.bucket_ms, Math.max(1000, h.at - points[i]!.ts)) : h.bucket_ms) / 1000;
  const sum = (of: (p: Point) => number) => points.reduce((n, p) => n + of(p), 0);
  // The fill tells the sources apart. With one of them there is nothing to tell.
  const marked = sum((p) => from(p, sources[1])) > 0 && (!debridOnly || sum((p) => from(p, sources[0])) > 0);
  const shown = series.filter((s) => !hidden.has(s.key));
  // Another window may have one source only: what was hidden before has no button there to bring it back.
  const shownSources = sources.filter((s) => !marked || !hidden.has(s.key));
  /** What the legend left of a bucket, for one use. */
  const use = (p: Point, s: (typeof series)[number]) => shownSources.reduce((n, source) => n + part(p, source, s), 0);
  const peak = Math.max(0, ...points.map((p, i) => shown.reduce((n, s) => n + use(p, s), 0) / secs(i)));
  const top = peak > 0 ? nice(peak) : 0;
  const failed = (p: Point) => errorsOf(p, shownSources);
  const worst = Math.max(0, ...points.map(failed));
  const errors = sum((p) => errorsOf(p, sources));
  const downloaded = (p: Point) => sources.reduce((n, source) => n + from(p, source), 0);
  const peakFetch = Math.max(totals.peak_fetch_bps, ...points.map((p) => p.peak_download_bps));
  const peakRead = Math.max(0, ...points.map((p) => p.peak_bps));
  const empty = points.every((p) => downloaded(p) === 0 && errorsOf(p, sources) === 0);
  const id = useId();
  const at = hover == null ? undefined : points[hover];
  const fade = (i: number) => (hover != null && i !== hover ? 0.35 : 1) * (i === last ? 0.5 : 1);
  const toggle = (key: string) =>
    setHidden((prev) => {
      const next = new Set(prev);
      if (!next.delete(key)) next.add(key);
      return next;
    });
  const pick = (e: PointerEvent<HTMLElement>) => {
    const r = e.currentTarget.getBoundingClientRect();
    setHover(Math.min(n - 1, Math.max(0, Math.floor(((e.clientX - r.left) / r.width) * n))));
  };
  const plot = useRef<HTMLDivElement>(null);
  const tip = useRef<HTMLDivElement>(null);
  // Beside the hovered bar on its roomier side, pulled in as far as the plot's edges need.
  useLayoutEffect(() => {
    const box = plot.current;
    const el = tip.current;
    if (hover == null || !box || !el) return;
    const slot = box.clientWidth / n;
    const beside = hover < n / 2 ? (hover + 1) * slot + 8 : hover * slot - 8 - el.offsetWidth;
    el.style.left = `${Math.max(0, Math.min(beside, box.clientWidth - el.offsetWidth))}px`;
  });
  /** One bucket's bars from the bottom up, 1 px apart. */
  const stack = (p: Point, i: number) => {
    let base = LABEL + BARS;
    return shown.flatMap((s) =>
      shownSources.map((source) => {
        const gap = base < LABEL + BARS ? 1 : 0;
        const height = top > 0 ? (part(p, source, s) / secs(i) / top) * BARS - gap : 0;
        // Thinner than half a pixel would only smudge.
        if (height < 0.5) return null;
        base -= height + gap;
        const fill = marked && source.key === "debrid" ? `url(#${id}-${s.key})` : s.color;
        return <rect key={s.key + source.key} x={i + 0.15} y={base} width={0.7} height={height} fill={fill} />;
      }),
    );
  };
  const legend = (key: string, label: string, mark: ReactNode, total: number) => (
    <button
      key={key}
      type="button"
      aria-pressed={!hidden.has(key)}
      onClick={() => toggle(key)}
      className={cn("hover:bg-muted inline-flex items-center gap-1.5 rounded-md px-2 py-1.5", hidden.has(key) && "text-muted-foreground line-through")}
    >
      {mark}
      {label} · <span className="tabular-nums">{bytes(total, true)}</span>
    </button>
  );

  return (
    <Card
      sub
      title={t("overview.activity.title")}
      description={description}
      action={
        <dl className="grid w-full grid-cols-2 gap-x-6 gap-y-2 sm:flex sm:w-auto sm:gap-x-8 sm:text-right">
          {(
            [
              ["fetched", t("overview.activity.downloaded"), sum(downloaded), peakFetch],
              ["served", t("overview.activity.served"), totals.served, peakRead],
            ] as const
          ).map(([id, label, total, fastest]) => (
            <div key={id}>
              <dt className="text-muted-foreground text-xs">{label}</dt>
              <dd className="font-mono text-lg font-medium tabular-nums">{bytes(total, true)}</dd>
              {fastest > 0 && <dd className="text-muted-foreground text-xs tabular-nums">{t("overview.activity.peak", { rate: rate(fastest, true) })}</dd>}
            </div>
          ))}
        </dl>
      }
    >
      <div className="-mx-2 mb-2 flex flex-wrap items-center gap-x-4 text-xs">
        <div className="flex flex-wrap items-center">
          {series.map((s) =>
            legend(
              s.key,
              t(s.label),
              <Swatch color={s.color} className={cn(hidden.has(s.key) && "opacity-40")} />,
              sum((p) => sources.reduce((n, source) => n + part(p, source, s), 0)),
            ),
          )}
          <span className="inline-flex items-center gap-1.5 px-2 py-1.5">
            <Swatch color="var(--destructive)" />
            {t("overview.activity.errors")} · <span className={cn("tabular-nums", errors > 0 && "text-destructive")}>{num(errors)}</span>
          </span>
        </div>
        {marked && (
          <div className="flex flex-wrap items-center">
            {sources.map((s) =>
              legend(s.key, t(s.label), <Swatch color={s.fill} className={cn(bar, hidden.has(s.key) && "opacity-40")} />, sum((p) => from(p, s))),
            )}
          </div>
        )}
      </div>
      <div
        ref={plot}
        className="relative min-w-0 touch-pan-y rounded-sm"
        tabIndex={0}
        role="group"
        aria-label={t("overview.activity.chart_label")}
        onPointerDown={pick}
        onPointerMove={pick}
        onPointerLeave={(e) => e.pointerType === "mouse" && setHover(null)}
        onFocus={() => setHover((i) => i ?? n - 1)}
        onBlur={() => setHover(null)}
        onKeyDown={(e) => {
          if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
          e.preventDefault();
          setHover((i) => Math.min(n - 1, Math.max(0, (i ?? n - 1) + (e.key === "ArrowLeft" ? -1 : 1))));
        }}
      >
        <svg viewBox={`0 0 ${n} ${HEIGHT}`} preserveAspectRatio="none" className="block w-full" style={{ height: HEIGHT }} aria-hidden>
          {/* `lined` for the bars: a unit of the plot is one bucket wide and one pixel high. */}
          {marked && (
            <defs>
              {series.map((s) => (
                <pattern key={s.key} id={`${id}-${s.key}`} width={1} height={3} patternUnits="userSpaceOnUse">
                  <rect width={1} height={3} fill={s.color} opacity={0.45} />
                  <rect width={1} height={1} fill={s.color} />
                </pattern>
              ))}
            </defs>
          )}
          {[LABEL, LABEL + BARS / 2, LABEL + BARS].map((y) => (
            <line key={y} x1={0} x2={n} y1={y} y2={y} stroke="var(--color-border)" vectorEffect="non-scaling-stroke" />
          ))}
          {points.map((p, i) => {
            const lane = failed(p) > 0 ? Math.max(2, (failed(p) / worst) * LANE) : 0;
            return (
              <g key={p.ts} opacity={fade(i)}>
                {stack(p, i)}
                {lane > 0 && <rect x={i + 0.15} y={HEIGHT - lane} width={0.7} height={lane} fill="var(--color-destructive)" />}
              </g>
            );
          })}
        </svg>
        {top > 0 && <span className="text-muted-foreground pointer-events-none absolute top-0 left-0 text-xs leading-4 tabular-nums">{rate(top, true)}</span>}
        {empty && (
          <p className="pointer-events-none absolute inset-x-0 flex items-center justify-center" style={{ top: LABEL, height: BARS }}>
            <span className="bg-card text-muted-foreground px-2">{t("overview.activity.empty")}</span>
          </p>
        )}
        <span className="sr-only" aria-live="polite">
          {at &&
            hover != null &&
            t(hover === last ? "overview.activity.aloud_so_far" : "overview.activity.aloud", {
              time: start(at.ts),
              rates: [
                ...shown.map((s) => t(s.aloud, { rate: rate(use(at, s) / secs(hover)) })),
                ...(marked ? shownSources.map((s) => t(s.aloud, { rate: rate(shown.reduce((n, x) => n + part(at, s, x), 0) / secs(hover)) })) : []),
              ].join(", "),
              count: failed(at),
            })}
        </span>
        {at && hover != null && (
          <div
            ref={tip}
            className="bg-popover text-popover-foreground pointer-events-none absolute top-2 z-10 w-max max-w-full rounded-md border px-3 py-2 text-xs tabular-nums shadow-md"
          >
            <div className="mb-1 font-medium">
              {start(at.ts)}
              {hover === last && <> · {t("overview.activity.so_far")}</>}
            </div>
            {shown.map((s) => (
              <div key={s.key} className="flex items-center gap-2">
                <Swatch color={s.color} />
                {t(s.tip, { rate: rate(use(at, s) / secs(hover)) })}
              </div>
            ))}
            {marked &&
              shownSources.map((s) => (
                <div key={s.key} className="flex items-center gap-2">
                  <Swatch color={s.fill} className={bar} />
                  {t(s.tip, { rate: rate(shown.reduce((n, x) => n + part(at, s, x), 0) / secs(hover)) })}
                </div>
              ))}
            {failed(at) > 0 && <div className="text-destructive">{t("overview.activity.tip_errors", { count: failed(at) })}</div>}
            <div className="text-muted-foreground mt-1">
              {at.peak_download_bps > 0
                ? t("overview.activity.tip_downloaded_peak", { size: bytes(downloaded(at)), rate: rate(at.peak_download_bps) })
                : t("overview.activity.tip_downloaded", { size: bytes(downloaded(at)) })}
            </div>
            <div className="text-muted-foreground">
              {at.peak_bps > 0
                ? t("overview.activity.tip_served_peak", { size: bytes(at.served), rate: rate(at.peak_bps) })
                : t("overview.activity.tip_served", { size: bytes(at.served) })}
            </div>
          </div>
        )}
        {points.length > 0 && (
          <div className="text-muted-foreground mt-2 flex justify-between text-xs tabular-nums">
            <span>{start(points[0]!.ts)}</span>
            <span className="hidden sm:inline">{start(points[Math.floor(points.length / 2)]!.ts)}</span>
            <span>{t("overview.activity.now")}</span>
          </div>
        )}
      </div>
    </Card>
  );
});

/** A tiny area chart; `max` shares one scale across rows. */
export function Spark({ values, color, max, bars, className = "h-7 w-28" }: { values: number[]; color: string; max?: number; bars?: boolean; className?: string }) {
  const n = Math.max(values.length, 1);
  const top = Math.max(1e-9, max ?? Math.max(...values, 0));
  const h = 28;
  const y = (v: number) => h - 1 - (v / top) * (h - 3);
  const pts = values.map((v, i) => `${i + 0.5},${y(v)}`).join(" ");
  return (
    <svg viewBox={`0 0 ${n} ${h}`} preserveAspectRatio="none" className={cn("block", className)} aria-hidden>
      <line x1={0} x2={n} y1={h - 1} y2={h - 1} stroke="var(--color-border)" vectorEffect="non-scaling-stroke" />
      {!(top > 1e-9 && values.some((v) => v > 0)) ? null : bars ? (
        values.map((v, i) => (v > 0 ? <rect key={i} x={i + 0.1} y={y(v)} width={0.8} height={h - 1 - y(v)} fill={color} /> : null))
      ) : (
        <>
          <polygon points={`0.5,${h - 1} ${pts} ${n - 0.5},${h - 1}`} fill={color} opacity={0.15} />
          <polyline points={pts} fill="none" stroke={color} strokeWidth={1.25} strokeLinejoin="round" vectorEffect="non-scaling-stroke" />
        </>
      )}
    </svg>
  );
}

type Read = Schemas["RecentRead"];

/** Players reopen the file on every seek; reopens by one program within this gap are one playback. */
const SAME_PLAYBACK_MS = 120_000;
const program = (r: Read) => `${r.delivery} ${r.client.replace(/ \(pid [^)]*\)/, "")}`;

/** A FUSE caller's process name and, apart, the ids behind it; only the name when the process is hidden. */
const caller = (client: string) => {
  const m = /^(.+?) \((pid [^)]*)\) · (uid .*)$/.exec(client);
  return m ? { name: m[1]!, ids: `${m[2]} · ${m[3]}` } : { name: client };
};

function Client({ client }: { client: string }) {
  const { t } = useTranslation();
  const { name, ids } = caller(client);
  if (!ids) return name || t("overview.reads.unknown_client");
  return (
    <>
      {name} <InfoTip label={t("overview.reads.process_details")}>{ids}</InfoTip>
    </>
  );
}

/** `reads` newest first; each playback keeps that order. */
function playbacks(reads: Read[]) {
  const groups: { latest: Read; oldest: Read; reads: Read[] }[] = [];
  for (const r of reads) {
    const group = groups.find((g) => g.oldest.path === r.path && program(g.oldest) === program(r) && g.oldest.opened_at - r.closed_at <= SAME_PLAYBACK_MS);
    if (group) {
      group.reads.push(r);
      group.oldest = r;
    } else groups.push({ latest: r, oldest: r, reads: [r] });
  }
  return groups;
}

const sum = (reads: Read[], key: "served" | "stalls" | "stall_ms" | "seeks") => reads.reduce((n, r) => n + r[key], 0);
const stallText = (stalls: number, ms: number) => (stalls > 0 ? `${num(stalls)} · ${seconds(ms)}` : "0");

const READ_ROWS = 10;

const Reads = memo(function Reads({ reads }: { reads: Read[] }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState<Set<string>>(new Set());
  const [limit, setLimit] = useState(READ_ROWS);
  const all = playbacks(reads);
  const toggle = (key: string) =>
    setOpen((prev) => {
      const next = new Set(prev);
      if (!next.delete(key)) next.add(key);
      return next;
    });
  return (
    <section>
      <h2 className="mb-3 font-medium">{t("overview.reads.title")}</h2>
      {reads.length === 0 ? (
        <Empty title={t("overview.reads.empty")} />
      ) : (
        <Panel>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>{t("overview.reads.file")}</TableHead>
                <TableHead className="hidden sm:table-cell">{t("overview.reads.closed")}</TableHead>
                <TableHead className="text-right">{t("overview.reads.read")}</TableHead>
                <TableHead className="hidden text-right sm:table-cell">
                  {t("overview.first_byte.label")} <FirstByteTip />
                </TableHead>
                <TableHead className="hidden text-right sm:table-cell">
                  <span className="inline-flex items-center gap-1">
                    {t("overview.reads.stalls")}
                    <InfoTip label={t("overview.reads.stalls_about")}>{t("overview.reads.stalls_tip")}</InfoTip>
                  </span>
                </TableHead>
                <TableHead className="hidden text-right md:table-cell">{t("overview.reads.seeks")}</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {all.slice(0, limit).flatMap(({ latest, oldest, reads: g }) => {
                // Keyed by the oldest read so an open playback stays open as new reads join it.
                const key = `${oldest.opened_at}-${oldest.path}-${oldest.closed_at}`;
                if (g.length === 1) return [<ReadRow key={key} read={latest} />];
                const expanded = open.has(key);
                const waits = g.flatMap((r) => (r.first_byte_ms == null ? [] : [r.first_byte_ms])).sort((a, b) => a - b);
                const stalls = sum(g, "stalls");
                return [
                  <TableRow key={key}>
                    <TableCell className="w-full max-w-0">
                      <button
                        type="button"
                        className="flex w-full min-w-0 items-start gap-1.5 text-left"
                        aria-expanded={expanded}
                        onClick={() => toggle(key)}
                      >
                        <ChevronRight className={cn("text-muted-foreground mt-0.5 size-4 shrink-0 transition-transform", expanded && "rotate-90")} />
                        <span className="min-w-0">
                          <span className="block font-medium whitespace-normal wrap-anywhere" title={latest.path}>
                            <ReleaseName name={displayName(latest.path)} />
                          </span>
                          <span className="text-muted-foreground block text-xs whitespace-normal wrap-anywhere">
                            {latest.delivery === "fuse" ? "FUSE" : "WebDAV"} · {caller(latest.client).name || t("overview.reads.unknown_client")} ·{" "}
                            {t("overview.reads.opens", { count: g.length })}
                            <span className="sm:hidden"> · {ago(latest.closed_at)}</span>
                            {stalls > 0 && <span className="text-warning-text sm:hidden"> · {t("overview.reads.stall_count", { count: stalls })}</span>}
                          </span>
                        </span>
                      </button>
                    </TableCell>
                    <TableCell className="text-muted-foreground hidden sm:table-cell" title={stamp(latest.closed_at)}>
                      {ago(latest.closed_at)}
                    </TableCell>
                    <TableCell className="text-right tabular-nums">{bytes(sum(g, "served"))}</TableCell>
                    <TableCell
                      className="hidden text-right tabular-nums sm:table-cell"
                      title={
                        waits.length > 1
                          ? t("overview.reads.median", { count: waits.length, min: fixed(waits[0]!), max: fixed(waits[waits.length - 1]!) })
                          : undefined
                      }
                    >
                      {waits.length === 0 ? "–" : millis(waits[Math.floor(waits.length / 2)]!)}
                    </TableCell>
                    <TableCell className={cn("hidden text-right tabular-nums sm:table-cell", stalls > 0 && "text-warning-text")}>{stallText(stalls, sum(g, "stall_ms"))}</TableCell>
                    <TableCell className="hidden text-right tabular-nums md:table-cell">{num(sum(g, "seeks"))}</TableCell>
                  </TableRow>,
                  ...(expanded ? g.map((r) => <ReadRow key={`${key}-${r.opened_at}-${r.closed_at}`} read={r} nested />) : []),
                ];
              })}
            </TableBody>
          </Table>
        </Panel>
      )}
      {all.length > READ_ROWS && (
        <div className="text-muted-foreground mt-3 flex items-center justify-end gap-2 text-xs">
          <span className="tabular-nums">
            {t("overview.reads.shown", { shown: Math.min(limit, all.length), total: all.length })}
          </span>
          {limit > READ_ROWS && (
            <Button variant="ghost" size="sm" onClick={() => setLimit(READ_ROWS)}>
              {t("overview.reads.show_fewer")}
            </Button>
          )}
          {limit < all.length && (
            <Button variant="outline" size="sm" onClick={() => setLimit((n) => n + READ_ROWS)}>
              {t("overview.reads.show_more")}
            </Button>
          )}
        </div>
      )}
    </section>
  );
});

function ReadRow({ read: r, nested }: { read: Read; nested?: boolean }) {
  const { t } = useTranslation();
  const pid = /\(pid (\d+)/.exec(r.client)?.[1];
  return (
    <TableRow className={cn(nested && "bg-muted/30")}>
      <TableCell className={cn("w-full max-w-0", nested && "pl-9")}>
        {nested ? (
          <div className="text-muted-foreground text-xs">
            {t("overview.reads.opened_at", { time: clock(r.opened_at) })}
            <span className="sm:hidden"> · {t("overview.reads.closed_at", { time: clock(r.closed_at) })}</span>
            {/* `pid` is the technical name of a process ID. */}
            {pid && ` · pid ${pid}`}
            {r.end_reason === "eof" && <> · {t("overview.reads.to_the_end")}</>}
          </div>
        ) : (
          <div className="flex min-w-0 items-start gap-1.5">
            {/* Lines up with the chevron on rows that expand. */}
            <span className="size-4 shrink-0" aria-hidden />
            <div className="min-w-0">
              <div className="font-medium whitespace-normal wrap-anywhere" title={r.path}>
                <ReleaseName name={displayName(r.path)} />
              </div>
              <div className="text-muted-foreground text-xs whitespace-normal wrap-anywhere">
                {r.delivery === "fuse" ? "FUSE" : "WebDAV"} · <Client client={r.client} />
                {r.end_reason === "eof" && <> · {t("overview.reads.to_the_end")}</>}
                <span className="sm:hidden"> · {ago(r.closed_at)}</span>
                {r.stalls > 0 && <span className="text-warning-text sm:hidden"> · {t("overview.reads.stall_count", { count: r.stalls })}</span>}
              </div>
            </div>
          </div>
        )}
      </TableCell>
      <TableCell className="text-muted-foreground hidden sm:table-cell" title={stamp(r.closed_at)}>
        {nested ? clock(r.closed_at) : ago(r.closed_at)}
      </TableCell>
      <TableCell className="text-right tabular-nums">{bytes(r.served)}</TableCell>
      <TableCell className="hidden text-right tabular-nums sm:table-cell">{r.first_byte_ms == null ? "–" : millis(r.first_byte_ms)}</TableCell>
      <TableCell className={cn("hidden text-right tabular-nums sm:table-cell", r.stalls > 0 && "text-warning-text")}>{stallText(r.stalls, r.stall_ms)}</TableCell>
      <TableCell className="hidden text-right tabular-nums md:table-cell">{num(r.seeks)}</TableCell>
    </TableRow>
  );
}
