import { useQuery, useQueryClient } from "@tanstack/react-query";
import type { TFunction } from "i18next";
import { ArrowDown, ArrowUp, Settings } from "lucide-react";
import { memo, useEffect, useRef, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import type { Schemas } from "../api/client";
import { useOutdated } from "../connection";
import { accountStates, accountTones, serviceNames } from "../debrid";
import { useDebridAccounts, useDebridOnly } from "../debrid-accounts";
import { ago, bucketTime, bytes, date, fixed, longDuration, millis, num, pct, rate, seconds, share, stamp } from "../format";
import type { MessageKey } from "../i18n";
import { cn } from "@/lib/utils";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { type Live, useLive } from "../live-sample";
import { Failure, InfoTip, Loading, NotRefreshed, PageHeader, ReadFailure, ReleaseName, Status, useReadFailed } from "../ui";
import { useSettings } from "../settings";
import { BucketState, BucketUnreadable, par2Jobs, useBucketStatus } from "../par2";
import { type BucketStatus, JOBS_UPLOADS_POLL_MS, access, bucketKey, uploading } from "../repair-bucket";
import {
  Card,
  type History,
  Spark,
  Tiles,
  type Window,
  WindowPicker,
  WriterError,
  bucketStart,
  displayName,
  name,
  series,
  useHistory,
} from "./overview";

type Score = Schemas["ProviderScore"];

// The window ends each description ("…, last 24 h"), so each description is one message per window.
const pageDescription: Record<Window, MessageKey> = {
  "1h": "stats.description.hour",
  "24h": "stats.description.day",
  "7d": "stats.description.week",
  "30d": "stats.description.month",
  all: "stats.description.all",
};
const quietText: Record<Window, MessageKey> = {
  "1h": "stats.quiet.hour",
  "24h": "stats.quiet.day",
  "7d": "stats.quiet.week",
  "30d": "stats.quiet.month",
  all: "stats.quiet.all",
};
/** The same two without Usenet, where only reads are counted. */
const readsDescription: Record<Window, MessageKey> = {
  "1h": "stats.description_reads.hour",
  "24h": "stats.description_reads.day",
  "7d": "stats.description_reads.week",
  "30d": "stats.description_reads.month",
  all: "stats.description_reads.all",
};
const quietReads: Record<Window, MessageKey> = {
  "1h": "stats.quiet_reads.hour",
  "24h": "stats.quiet_reads.day",
  "7d": "stats.quiet_reads.week",
  "30d": "stats.quiet_reads.month",
  all: "stats.quiet_reads.all",
};
const providersDescription: Record<Window, MessageKey> = {
  "1h": "stats.providers.description.hour",
  "24h": "stats.providers.description.day",
  "7d": "stats.providers.description.week",
  "30d": "stats.providers.description.month",
  all: "stats.providers.description.all",
};
const workloadsDescription: Record<Window, MessageKey> = {
  "1h": "stats.workloads.description.hour",
  "24h": "stats.workloads.description.day",
  "7d": "stats.workloads.description.week",
  "30d": "stats.workloads.description.month",
  all: "stats.workloads.description.all",
};
/** `all` keeps the last 90 days of reads. */
const topReadsDescription: Record<Window, MessageKey> = {
  "1h": "stats.top_reads.description.hour",
  "24h": "stats.top_reads.description.day",
  "7d": "stats.top_reads.description.week",
  "30d": "stats.top_reads.description.month",
  all: "stats.top_reads.description.all",
};
/** `all` keeps the last 90 days of reads. */
const appsDescription: Record<Window, MessageKey> = {
  "1h": "stats.apps.description.hour",
  "24h": "stats.apps.description.day",
  "7d": "stats.apps.description.week",
  "30d": "stats.apps.description.month",
  all: "stats.apps.description.all",
};
const debridDescription: Record<Window, MessageKey> = {
  "1h": "stats.debrid.description.hour",
  "24h": "stats.debrid.description.day",
  "7d": "stats.debrid.description.week",
  "30d": "stats.debrid.description.month",
  all: "stats.debrid.description.all",
};
const rescuesDescription: Record<Window, MessageKey> = {
  "1h": "stats.rescues.description.hour",
  "24h": "stats.rescues.description.day",
  "7d": "stats.rescues.description.week",
  "30d": "stats.rescues.description.month",
  all: "stats.rescues.description.all",
};

export function Stats() {
  const { t } = useTranslation();
  const [span, setSpan] = useState<Window>("24h");
  // Kept fresh by the `live` server-sent event; only the provider table reads it.
  const live = useLive();
  const history = useHistory(span);
  const error = live.data?.writer_error ?? history.data?.writer_error;
  const h = history.data;
  // The lists are read from the store, which is a moment behind the totals.
  const debridOnly = useDebridOnly();
  const quiet = h && h.totals.requests === 0 && h.totals.reads === 0 && h.top_reads.length === 0 && h.apps.length === 0;

  return (
    <>
      <PageHeader title={t("stats.title")} description={debridOnly ? t(readsDescription[span]) : t(pageDescription[span])}>
        <WindowPicker value={span} onChange={setSpan} />
      </PageHeader>
      <WriterError error={error} />
      {history.isPending ? (
        <Loading />
      ) : !history.data ? (
        <Failure error={history.error} />
      ) : (
        <div className="space-y-6">
          <NotRefreshed query={history} />
          {quiet ? (
            <p className="text-muted-foreground rounded-lg border border-dashed px-6 py-8 text-center">
              {debridOnly ? t(quietReads[span]) : t(quietText[span])}
            </p>
          ) : (
            <>
              <Providers history={history.data} live={live.data} span={span} />
              <Workloads history={history.data} span={span} />
              <Rescues history={history.data} span={span} />
              <TopReads history={history.data} span={span} />
              <Apps history={history.data} span={span} />
            </>
          )}
          <Debrid history={history.data} span={span} />
          <Catalogue history={history.data} />
          <Lifetime history={history.data} debridOnly={debridOnly} />
          <RepairBucket />
        </div>
      )}
    </>
  );
}

/** Smallest bar for a bucket with an outage, so a short one in a long bucket stays visible. */
const MIN_OUTAGE = 0.25;

/** Share of each bucket a provider's circuit breaker was open. */
function outages(key: string, name: string, score: Score | undefined, h: History) {
  const bucket = h.bucket_ms;
  return h.points.map((p, i) => {
    let open = 0;
    let hit = (score?.points[i]?.trips ?? 0) > 0;
    for (const e of h.breaker_events) {
      // Outages stored before keys were carry only the name.
      if (e.provider_key != null ? e.provider_key !== key : e.provider !== name) continue;
      const end = p.ts + bucket;
      const from = Math.max(e.at, p.ts);
      const to = Math.min(e.at + e.open_ms, end);
      if (to > from) open += to - from;
      if (to > from || (e.at >= p.ts && e.at < end)) hit = true;
    }
    return hit ? Math.min(1, Math.max(MIN_OUTAGE, open / bucket)) : 0;
  });
}

/** How often the Stats page reloads settings, to notice provider changes that live data does not show. */
const SETTINGS_RELOAD_MS = 60_000;

function Providers({ history: h, live, span }: { history: History; live?: Live; span: Window }) {
  const { t } = useTranslation();
  const outdated = useOutdated();
  // Settings are not pushed live, so a provider level changed in another browser reloads them; otherwise a removed
  // level stays in the cached settings and shifts the fallback numbers. Live data leaves out disabled providers, so a
  // change to those alone only shows up on the periodic reload.
  const settings = useSettings(SETTINGS_RELOAD_MS);
  const client = useQueryClient();
  const shape = live ? live.providers.map((p) => `${p.key}:${p.priority}`).sort().join(",") : null;
  const seen = useRef(shape);
  useEffect(() => {
    if (shape == null || shape === seen.current) return;
    const first = seen.current == null;
    seen.current = shape;
    if (!first) void client.invalidateQueries({ queryKey: ["settings"] });
  }, [shape, client]);
  const now = new Map(live?.providers.map((p) => [p.key, p]));
  const scores = new Map(h.providers.map((p) => [p.key, p]));
  const keys = [...new Set([...(live?.providers.map((p) => p.key) ?? []), ...h.providers.map((p) => p.key)])].sort(
    (a, b) => (now.get(a)?.priority ?? Number.MAX_SAFE_INTEGER) - (now.get(b)?.priority ?? Number.MAX_SAFE_INTEGER),
  );
  if (keys.length === 0) return null;
  // Fallback levels are numbered as in Settings › Providers: the distinct priorities after the first.
  // Live data leaves out disabled providers, so the levels come from the configured ones, plus any live priority the
  // cached settings do not hold yet (a provider added in another browser).
  const configured = [...(settings.data?.settings.providers ?? []), ...(live?.providers ?? [])];
  const levels = [...new Set(configured.map((p) => p.priority))].sort((a, b) => a - b);
  const total = h.providers.reduce((s, p) => s + p.attempts, 0);
  if (total === 0) return null;
  const several = h.providers.length > 1;
  const secs = h.bucket_ms / 1000;
  return (
    <Card
      title={t("stats.providers.title")}
      description={[t(providersDescription[span]), h.totals.trips > 0 && t("stats.providers.circuit_trips", { count: h.totals.trips })]
        .filter(Boolean)
        .join(" · ")}
      action={
        <Button variant="ghost" size="sm" asChild>
          <Link to="/settings/providers">
            <Settings />
            {t("stats.providers.settings")}
          </Link>
        </Button>
      }
    >
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>{t("stats.providers.provider")}</TableHead>
            <TableHead className="hidden 2xl:table-cell">{t("stats.providers.outages")}</TableHead>
            <TableHead className="text-right">{t("stats.requests")}</TableHead>
            <TableHead className="hidden xl:table-cell">{t("stats.providers.rate")}</TableHead>
            <TableHead className="hidden md:table-cell">{t("stats.errors")}</TableHead>
            <TableHead className="hidden md:table-cell">
              <span className="inline-flex items-center gap-1">
                {t("stats.missing")}
                <InfoTip label={t("stats.providers.missing_about")}>{t("stats.providers.missing_tip")}</InfoTip>
              </span>
            </TableHead>
            <TableHead className="text-right">
              <span className="inline-flex items-center gap-1">
                {t("stats.latency.label")}
                <InfoTip label={t("stats.latency.about")}>{t("stats.providers.latency_tip")}</InfoTip>
              </span>
            </TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {keys.map((key) => {
            const n = now.get(key);
            const s: Score | undefined = scores.get(key);
            const name = n?.name ?? s?.name ?? key;
            const points = s?.points ?? [];
            const failures = s ? (s.failures > 0 ? `${num(s.failures)} · ${share(s.failures, s.attempts)}` : "0") : "–";
            const missing = s ? (s.missing > 0 ? `${num(s.missing)} · ${share(s.missing, s.attempts)}` : "0") : "–";
            return (
              <TableRow key={key}>
                <TableCell className="w-full max-w-0">
                  <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                    <Status
                      tone={!n || outdated ? "muted" : n.open_for_ms != null ? "destructive" : n.live > 0 ? "success" : "muted"}
                      className="max-w-full min-w-0"
                    >
                      <span className={cn("font-medium whitespace-normal wrap-anywhere sm:truncate", !n && "text-muted-foreground")} title={name}>
                        {name}
                      </span>
                    </Status>
                    {n && levels.indexOf(n.priority) > 0 && (
                      <Badge variant="secondary">{t("stats.providers.fallback", { level: levels.indexOf(n.priority) })}</Badge>
                    )}
                    {!n && <Badge variant="outline">{t("stats.providers.removed")}</Badge>}
                    {n?.open_for_ms != null && !outdated && (
                      <span className="text-destructive text-xs">{t("stats.providers.paused", { seconds: fixed(Math.ceil(n.open_for_ms / 1000)) })}</span>
                    )}
                  </div>
                  {s && (s.failures > 0 || s.missing > 0 || s.trips > 0) && (
                    <div className="text-muted-foreground mt-0.5 text-xs whitespace-normal tabular-nums md:hidden">
                      <span className={cn(s.failures > 0 && "text-destructive")}>{t("stats.providers.error_count", { count: s.failures })}</span> ·{" "}
                      <span className="inline-flex max-w-full items-end gap-1 align-bottom">
                        <span className="min-w-0 wrap-anywhere">{t("stats.providers.missing_count", { count: s.missing })}</span>
                        <InfoTip label={t("stats.providers.missing_about")}>{t("stats.providers.missing_tip")}</InfoTip>
                      </span>
                      {s.trips > 0 && <> · {t("stats.providers.trip_count", { count: s.trips })}</>}
                    </div>
                  )}
                </TableCell>
                <TableCell className="hidden 2xl:table-cell">
                  <Spark values={outages(key, name, s, h)} max={1} color="var(--color-destructive)" bars />
                </TableCell>
                <TableCell className="text-right tabular-nums">
                  {s ? num(s.attempts) : "–"}
                  {s && (
                    <div className="text-muted-foreground text-xs">
                      {bytes(s.bytes)}
                      {several && <span className="hidden sm:inline"> · {share(s.attempts, total)}</span>}
                    </div>
                  )}
                </TableCell>
                <TableCell className="hidden xl:table-cell">
                  <Spark values={points.map((p) => p.bytes / secs)} color="var(--color-chart-imports)" />
                  <div className="text-muted-foreground mt-1 grid grid-cols-[auto_auto] justify-between gap-x-3 text-xs tabular-nums">
                    <span>{t("stats.providers.peak")}</span>
                    <span>{s ? rate(s.peak_bps) : "–"}</span>
                    <span className="inline-flex items-center gap-1">
                      {t("stats.providers.busy_avg")}
                      <InfoTip label={t("stats.providers.busy_avg_about")}>{t("stats.providers.busy_avg_tip")}</InfoTip>
                    </span>
                    <span>{s && s.active_ms > 0 ? rate(s.bytes / (s.active_ms / 1000)) : "–"}</span>
                  </div>
                </TableCell>
                <TableCell className="hidden md:table-cell">
                  <Spark values={points.map((p) => p.failures)} color="var(--color-destructive)" />
                  <div className={cn("text-xs tabular-nums", s && s.failures > 0 ? "text-destructive" : "text-muted-foreground")}>{failures}</div>
                  {s && s.retried > 0 && (
                    <div className="text-muted-foreground flex items-center gap-1 text-xs tabular-nums">
                      {t("stats.providers.recovered", { count: s.retried })}
                      <InfoTip label={t("stats.providers.recovered_about")}>{t("stats.providers.recovered_tip")}</InfoTip>
                    </div>
                  )}
                  {s && (s.trips > 0 || s.connect_failures > 0) && (
                    <div className="text-muted-foreground flex items-center gap-1 text-xs tabular-nums">
                      {t("stats.providers.trip_count", { count: s.trips })} · {t("stats.providers.connect_failure_count", { count: s.connect_failures })}
                      <InfoTip label={t("stats.providers.trips_about")}>{t("stats.providers.trips_tip")}</InfoTip>
                    </div>
                  )}
                </TableCell>
                {/* Neutral: these misses include health checks, which miss by design, and the API has no per-provider playback count. */}
                <TableCell className="hidden md:table-cell">
                  <Spark values={points.map((p) => p.missing)} color="var(--color-muted-foreground)" />
                  <div className="text-muted-foreground text-xs tabular-nums">{missing}</div>
                </TableCell>
                <TableCell className="text-right tabular-nums">
                  {latency(s?.p50_us)}
                  {s?.p95_us != null && (
                    <div className="text-muted-foreground text-xs">
                      <div>{t("stats.latency.p95", { time: latency(s.p95_us) })}</div>
                      <div>{t("stats.latency.p99", { time: latency(s.p99_us) })}</div>
                    </div>
                  )}
                </TableCell>
              </TableRow>
            );
          })}
        </TableBody>
      </Table>
    </Card>
  );
}

const latency = (us?: number | null) => (us == null ? "–" : millis(Math.round(us / 1000)));

const workloadSeries = Object.fromEntries(series.map((s) => [s.key, s]));

const Workloads = memo(function Workloads({ history: h, span }: { history: History; span: Window }) {
  const { t } = useTranslation();
  const rows = h.workloads;
  const total = rows.reduce((n, w) => n + w.bytes, 0);
  if (rows.every((w) => w.requests === 0 && w.bytes === 0)) return null;
  return (
    <Card title={t("stats.workloads.title")} description={t(workloadsDescription[span])}>
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>{t("stats.workloads.workload")}</TableHead>
            {/* "Heruntergeladen" is one word wider than a phone column; it hyphenates instead. */}
            <TableHead className="text-right whitespace-normal hyphens-auto">{t("stats.workloads.downloaded")}</TableHead>
            <TableHead className="hidden text-right sm:table-cell">{t("stats.requests")}</TableHead>
            <TableHead className="hidden text-right md:table-cell">{t("stats.errors")}</TableHead>
            <TableHead className="hidden text-right md:table-cell">{t("stats.missing")}</TableHead>
            <TableHead className="text-right">
              <span className="inline-flex items-center gap-1">
                {t("stats.latency.label")}
                <InfoTip label={t("stats.latency.about")}>{t("stats.workloads.latency_tip")}</InfoTip>
              </span>
            </TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {rows.map((w) => {
            const s = workloadSeries[w.workload];
            return (
              <TableRow key={w.workload}>
                <TableCell className="whitespace-normal">
                  <span className="flex items-center gap-2 font-medium">
                    <span className="size-2 shrink-0 rounded-full" style={{ background: s?.color }} aria-hidden />
                    {/* Long single words ("Integritätsprüfungen") hyphenate by the page's `lang`, or break, instead of widening the table. */}
                    <span className="min-w-0 hyphens-auto wrap-anywhere">
                      {/* A workload this UI does not know yet shows as the server names it. */}
                      {s ? t(s.label) : <span lang="en">{w.workload}</span>}
                    </span>
                  </span>
                </TableCell>
                <TableCell className="text-right tabular-nums">
                  {bytes(w.bytes)}
                  <div className="text-muted-foreground hidden text-xs sm:block">{share(w.bytes, total)}</div>
                </TableCell>
                <TableCell className="hidden text-right tabular-nums sm:table-cell">{num(w.requests)}</TableCell>
                <TableCell className={cn("hidden text-right tabular-nums md:table-cell", w.failures > 0 && "text-destructive")}>
                  {w.failures > 0 ? `${num(w.failures)} · ${share(w.failures, w.requests)}` : "0"}
                </TableCell>
                {/* Health checks miss by design: they look for articles a provider lost, so their misses stay neutral. */}
                <TableCell className={cn("hidden text-right tabular-nums md:table-cell", w.missing > 0 && w.workload !== "health" && "text-warning-text")}>
                  {w.missing > 0 ? `${num(w.missing)} · ${share(w.missing, w.requests)}` : "0"}
                </TableCell>
                <TableCell className="text-right tabular-nums">
                  {latency(w.p50_us)}
                  {w.p95_us != null && <div className="text-muted-foreground text-xs">{t("stats.latency.p95", { time: latency(w.p95_us) })}</div>}
                </TableCell>
              </TableRow>
            );
          })}
        </TableBody>
      </Table>
    </Card>
  );
});

const TopReads = memo(function TopReads({ history: h, span }: { history: History; span: Window }) {
  const { t } = useTranslation();
  const top = h.top_reads;
  if (top.length === 0) return null;
  const most = top[0]!.served;
  return (
    <Card title={t("stats.top_reads.title")} description={t(topReadsDescription[span])}>
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>{t("stats.top_reads.file")}</TableHead>
            <TableHead className="hidden w-40 md:table-cell">
              <span className="sr-only">{t("stats.share")}</span>
            </TableHead>
            <TableHead className="text-right">{t("stats.read")}</TableHead>
            <TableHead className="text-right">{t("stats.opens")}</TableHead>
            <TableHead className="hidden text-right sm:table-cell">{t("stats.top_reads.last_read")}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {top.map((r) => (
            <TableRow key={r.item_id}>
              <TableCell className="w-full max-w-0">
                <Link
                  to={`/explorer?${new URLSearchParams({ item: r.item_id, search: name(r.path) })}`}
                  className="block truncate font-medium hover:underline"
                  title={r.path}
                >
                  <ReleaseName name={displayName(r.path)} />
                </Link>
              </TableCell>
              <TableCell className="hidden md:table-cell">
                <div className="bg-muted h-1.5 overflow-hidden rounded-full">
                  <div className="bg-primary h-full rounded-full" style={{ width: `${most > 0 ? (r.served / most) * 100 : 0}%` }} />
                </div>
              </TableCell>
              <TableCell className="text-right tabular-nums">{bytes(r.served)}</TableCell>
              <TableCell className="text-right tabular-nums">{num(r.reads)}</TableCell>
              <TableCell className="text-muted-foreground hidden text-right sm:table-cell" title={stamp(r.last_read_at)}>
                {ago(r.last_read_at)}
              </TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </Card>
  );
});

const Apps = memo(function Apps({ history: h, span }: { history: History; span: Window }) {
  const { t } = useTranslation();
  const apps = h.apps;
  if (apps.length === 0) return null;
  const most = apps[0]!.served;
  return (
    <Card title={t("stats.apps.title")} description={t(appsDescription[span])}>
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>{t("stats.apps.app")}</TableHead>
            <TableHead className="hidden w-40 md:table-cell">
              <span className="sr-only">{t("stats.share")}</span>
            </TableHead>
            <TableHead className="text-right">{t("stats.read")}</TableHead>
            <TableHead className="text-right">{t("stats.opens")}</TableHead>
            <TableHead className="hidden text-right sm:table-cell">{t("stats.apps.time_open")}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {apps.map((a) => (
            <TableRow key={`${a.delivery}-${a.app}`}>
              <TableCell className="w-full max-w-0">
                <div className="flex min-w-0 items-center gap-2">
                  <span className="truncate font-medium" title={a.app}>
                    {a.app || t("stats.apps.unknown")}
                  </span>
                  <Badge variant="outline" className="shrink-0">
                    {a.delivery === "fuse" ? "FUSE" : "WebDAV"}
                  </Badge>
                </div>
              </TableCell>
              <TableCell className="hidden md:table-cell">
                <div className="bg-muted h-1.5 overflow-hidden rounded-full">
                  <div className="bg-primary h-full rounded-full" style={{ width: `${most > 0 ? (a.served / most) * 100 : 0}%` }} />
                </div>
              </TableCell>
              <TableCell className="text-right tabular-nums">{bytes(a.served)}</TableCell>
              <TableCell className="text-right tabular-nums">{num(a.reads)}</TableCell>
              <TableCell className="text-muted-foreground hidden text-right sm:table-cell">{longDuration(a.open_ms)}</TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </Card>
  );
});

function tally(items: { key: string; count: number }[]) {
  const by = new Map<string, number>();
  for (const { key, count } of items) by.set(key, (by.get(key) ?? 0) + count);
  return [...by].sort((a, b) => b[1] - a[1]);
}

/** One color per reason on every window (DESIGN.md › Data palettes); the sort only orders the legend. */
const reasonColors: Partial<Record<string, string>> = {
  not_found: "var(--color-warning)",
  timeout: "var(--color-destructive)",
  corrupt: "var(--color-chart-imports)",
  network: "var(--color-primary)",
};
const reasonColor = (reason: string) => reasonColors[reason] ?? "var(--color-muted-foreground)";

/** How the first provider's attempt ended, as the server labels it. */
const reasonLabels: Partial<Record<string, MessageKey>> = {
  not_found: "stats.rescues.reason.not_found",
  cancelled: "stats.rescues.reason.cancelled",
  timeout: "stats.rescues.reason.timeout",
  auth: "stats.rescues.reason.auth",
  network: "stats.rescues.reason.network",
  protocol: "stats.rescues.reason.protocol",
  corrupt: "stats.rescues.reason.corrupt",
  other: "stats.rescues.reason.other",
};

const Rescues = memo(function Rescues({ history: h, span }: { history: History; span: Window }) {
  const { t } = useTranslation();
  const totals = h.totals;
  if (h.providers.length < 2 && totals.rescues === 0) return null;
  const saves = tally(h.rescues.map((r) => ({ key: r.to, count: r.count })));
  const misses = tally(h.rescues.map((r) => ({ key: r.from, count: r.count })));
  const reasons = tally(h.rescues.map((r) => ({ key: r.reason, count: r.count })));
  // A reason this UI does not know yet shows as the server names it ("disk_full" → "Disk full").
  const reasonLabel = (r: string) => {
    const key = reasonLabels[r];
    return key ? t(key) : r.charAt(0).toUpperCase() + r.slice(1).replaceAll("_", " ");
  };
  const busiest = h.points.reduce<History["points"][number] | undefined>((best, p) => (p.rescues > (best?.rescues ?? 0) ? p : best), undefined);
  const prev = h.previous_rescues;
  const change = prev == null || prev === 0 ? null : Math.round(((totals.rescues - prev) / prev) * 100);

  return (
    <Card
      title={t("stats.rescues.fallback_title")}
      description={t(rescuesDescription[span])}
      action={
        change != null && (
          <div className="text-right">
            <div className="inline-flex items-center gap-1 text-sm tabular-nums">
              {change > 0 ? (
                <ArrowUp className="size-3.5" aria-label={t("stats.rescues.up")} />
              ) : (
                <ArrowDown className="size-3.5" aria-label={t("stats.rescues.down")} />
              )}
              {pct(Math.abs(change))}
            </div>
            <div className="text-muted-foreground text-xs">{t("stats.rescues.vs_previous")}</div>
          </div>
        )
      }
    >
      <div className="flex items-baseline gap-4">
        <span className="font-mono text-lg font-medium tabular-nums">{num(totals.rescues)}</span>
        <div>
          <div>{t("stats.rescues.rescued", { count: totals.rescues })}</div>
          <div className="text-muted-foreground text-xs">{t("stats.rescues.share", { share: share(totals.rescues, totals.requests) })}</div>
        </div>
      </div>
      {totals.rescues > 0 && (
        <>
          <div className="mt-5 grid gap-3 sm:grid-cols-2">
            {(
              [
                { id: "saves", label: "stats.rescues.most_saves", unit: "stats.rescues.saves", top: saves[0], tone: "" },
                { id: "misses", label: "stats.rescues.most_misses", unit: "stats.rescues.misses", top: misses[0], tone: "text-warning-text" },
              ] as const
            ).map(({ id, label, unit, top, tone }) => {
              const [who, n] = top ?? ["–", 0];
              return (
                <div key={id} className="bg-muted/50 min-w-0 rounded-md p-3">
                  <div className="text-muted-foreground text-xs">{t(label)}</div>
                  <div className="mt-0.5 truncate font-medium" title={who}>
                    {who}
                  </div>
                  <div className="mt-2 text-sm tabular-nums">
                    <Trans i18nKey={unit} count={n} components={{ n: <span className={tone} />, unit: <span className="text-muted-foreground" /> }} />
                  </div>
                </div>
              );
            })}
          </div>
          <div className="mt-5">
            <div className="text-muted-foreground mb-2 text-xs">{t("stats.rescues.why")}</div>
            <div className="bg-muted flex h-2 overflow-hidden rounded-full">
              {reasons.map(([reason, n]) => (
                <div
                  key={reason}
                  style={{ width: `${(n / totals.rescues) * 100}%`, background: reasonColor(reason) }}
                  title={t("stats.rescues.reason_count", { reason: reasonLabel(reason), rescues: n })}
                />
              ))}
            </div>
            <div className="mt-2 flex flex-wrap gap-x-4 gap-y-1 text-xs">
              {reasons.map(([reason, n]) => (
                <span key={reason} className="inline-flex items-center gap-1.5">
                  <span className="size-2 rounded-full" style={{ background: reasonColor(reason) }} aria-hidden />
                  <span lang={reasonLabels[reason] ? undefined : "en"}>{reasonLabel(reason)}</span>{" "}
                  <span className="text-muted-foreground tabular-nums">{num(n)}</span>
                </span>
              ))}
            </div>
          </div>
          <div className="mt-5">
            <div className="text-muted-foreground mb-1 flex justify-between border-b pb-2 text-xs">
              <span>{t("stats.rescues.needed_rescuing")}</span>
              <span>{t("stats.rescues.misses_column")}</span>
            </div>
            {misses.map(([who, n]) => (
              <div key={who} className="flex items-center gap-4 border-b py-2 last:border-0">
                <span className="w-40 truncate" title={who}>
                  {who}
                </span>
                <div className="bg-muted h-1.5 flex-1 overflow-hidden rounded-full">
                  <div className="bg-warning/80 h-full rounded-full" style={{ width: `${(n / misses[0]![1]) * 100}%` }} />
                </div>
                <span className="w-16 text-right tabular-nums">{num(n)}</span>
                <span className="text-muted-foreground w-12 text-right text-xs tabular-nums">{share(n, totals.rescues)}</span>
              </div>
            ))}
          </div>
          {busiest && (
            <p className="text-muted-foreground mt-4 text-xs">
              {t("stats.rescues.busiest", { time: bucketStart(t, busiest.ts, h.bucket_ms), rescues: busiest.rescues })}
            </p>
          )}
        </>
      )}
    </Card>
  );
});

const Catalogue = memo(function Catalogue({ history: h }: { history: History }) {
  const { t } = useTranslation();
  const c = h.catalogue;
  return (
    <Card title={t("stats.library.title")} description={t("stats.library.description")}>
      <Tiles
        flush
        tiles={[
          [t("stats.library.files"), num(c.files)],
          [t("stats.library.total_size"), bytes(c.bytes)],
          [t("stats.library.largest_file"), bytes(c.largest)],
          [t("stats.library.added_7d"), num(c.added_7d)],
        ]}
      />
    </Card>
  );
});

function since(t: TFunction, ms: number) {
  const days = Math.floor((Date.now() - ms) / 86_400_000);
  if (days < 1) return t("stats.lifetime.since", { date: date(ms) });
  if (days < 60) return t("stats.lifetime.last_days", { count: days });
  const months = Math.floor(days / 30);
  return months < 24 ? t("stats.lifetime.last_months", { count: months }) : t("stats.lifetime.last_years", { count: Math.floor(months / 12) });
}

const Lifetime = memo(function Lifetime({ history: h, debridOnly }: { history: History; debridOnly: boolean }) {
  const { t } = useTranslation();
  const l = h.lifetime;
  const { busiest_day: day, busiest_hour: hour } = h.records;
  return (
    <Card title={t("stats.lifetime.title")} description={h.records.since == null ? t("stats.lifetime.empty") : since(t, h.records.since)}>
      <Tiles
        flush
        // Articles, rescues and the busiest times count what Usenet providers delivered.
        tiles={debridOnly ? [
          [t("stats.read"), bytes(l.served)],
          [t("stats.lifetime.sessions"), num(l.reads)],
          [t("stats.lifetime.time_reading"), longDuration(l.read_ms)],
        ] : [
          [t("stats.read"), bytes(l.served), t("stats.lifetime.from_providers", { size: bytes(l.fetched) })],
          [t("stats.lifetime.articles"), num(l.requests), t("stats.lifetime.rescued", { count: l.rescues })],
          [t("stats.lifetime.sessions"), num(l.reads)],
          [t("stats.lifetime.time_reading"), longDuration(l.read_ms)],
          [t("stats.lifetime.busiest_day"), day ? bytes(day.bytes) : "–", day && t("stats.lifetime.downloaded", { date: date(day.at, true) })],
          [
            t("stats.lifetime.busiest_hour"),
            hour ? bytes(hour.bytes) : "–",
            hour && t("stats.lifetime.downloaded", { date: bucketTime(hour.at, 3_600_000) }),
          ],
        ]}
      />
    </Card>
  );
});

/** Traffic of the debrid accounts. Never added to that of the providers: the two are paid and limited apart. */
function Debrid({ history: h, span }: { history: History; span: Window }) {
  const { t } = useTranslation();
  const settings = useSettings().data?.settings;
  const read = useDebridAccounts(10_000);
  const accounts = read.data;
  const old = useOutdated() || read.isError;
  if (!settings) return null;
  const known = settings.debrid.accounts;
  const traffic = new Map(h.debrid.map((d) => [d.account, d]));
  // An account that left the settings keeps its history, but nobody knows its name.
  const ids = [...new Set([...known.flatMap((a) => a.id ?? []), ...traffic.keys()])];
  if (ids.length === 0) return null;
  return (
    <Card
      title={t("stats.debrid.title")}
      description={t(debridDescription[span])}
      action={
        <Button variant="ghost" size="sm" asChild>
          <Link to="/settings/debrid">
            <Settings />
            {t("stats.debrid.settings")}
          </Link>
        </Button>
      }
    >
      <ReadFailure query={read} />
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>{t("explorer.hosted.account")}</TableHead>
            <TableHead className="text-right">{t("stats.debrid.received")}</TableHead>
            <TableHead className="hidden text-right sm:table-cell">{t("stats.debrid.served")}</TableHead>
            <TableHead className="hidden text-right md:table-cell">
              <span className="inline-flex items-center gap-1">
                {t("stats.debrid.unused")}
                <InfoTip label={t("stats.debrid.unused_about")}>{t("stats.debrid.unused_tip")}</InfoTip>
              </span>
            </TableHead>
            <TableHead className="hidden text-right md:table-cell">{t("stats.requests")}</TableHead>
            <TableHead className="hidden text-right lg:table-cell">
              <span className="inline-flex items-center gap-1">
                {t("stats.debrid.waits")}
                <InfoTip label={t("stats.debrid.waits_about")}>{t("stats.debrid.waits_tip")}</InfoTip>
              </span>
            </TableHead>
            <TableHead className="text-right">{t("debrid.facts.open")}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {ids.map((id) => {
            const a = known.find((account) => account.id === id);
            const now = a && accounts?.find((account) => account.id === id);
            const { fetched_bytes = 0, served_bytes = 0, abandoned_bytes = 0, api_requests = 0, file_requests = 0, waits = 0, waited_ms = 0 } =
              traffic.get(id) ?? {};
            return (
              <TableRow key={id}>
                <TableCell className="w-full max-w-0">
                  <Status tone={now && !old ? accountTones[now.state] : "muted"} className="max-w-full min-w-0">
                    <span className={cn("truncate font-medium", !a && "text-muted-foreground")} title={a?.name}>
                      {a ? a.name : t("stats.debrid.removed")}
                    </span>
                    {now && <span className="sr-only">{t(accountStates[now.state])}</span>}
                  </Status>
                  {a && a.name !== serviceNames[a.service] && <div className="text-muted-foreground pl-4 text-xs">{serviceNames[a.service]}</div>}
                  {/* The columns a phone has no room for. */}
                  <div className="text-muted-foreground pl-4 text-xs whitespace-normal tabular-nums sm:hidden">
                    {t("stats.debrid.sent_line", { size: bytes(served_bytes), time: seconds(waited_ms) })}
                  </div>
                </TableCell>
                <TableCell className="text-right tabular-nums">{bytes(fetched_bytes)}</TableCell>
                <TableCell className="hidden text-right tabular-nums sm:table-cell">{bytes(served_bytes)}</TableCell>
                <TableCell className="hidden text-right tabular-nums md:table-cell">
                  {bytes(abandoned_bytes)}
                  {fetched_bytes > 0 && <div className="text-muted-foreground text-xs">{share(abandoned_bytes, fetched_bytes)}</div>}
                </TableCell>
                <TableCell className="hidden text-right tabular-nums md:table-cell">
                  {num(api_requests + file_requests)}
                  <div className="text-muted-foreground text-xs">{t("stats.debrid.file_requests", { count: file_requests })}</div>
                </TableCell>
                <TableCell className="hidden text-right tabular-nums lg:table-cell">
                  {seconds(waited_ms)}
                  <div className="text-muted-foreground text-xs">{t("stats.debrid.wait_count", { count: waits })}</div>
                </TableCell>
                <TableCell className="text-right tabular-nums">{now && !old ? num(now.usage.open_reads) : "–"}</TableCell>
              </TableRow>
            );
          })}
        </TableBody>
      </Table>
    </Card>
  );
}

/**
 * The repair bucket's own transfers and referenced storage. They never enter the provider
 * statistics and do not follow the time window: the counters start with the connection.
 */
function RepairBucket() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const status = useBucketStatus();
  // Without the experiment there is no bucket I/O to count, so skip the catalog read.
  const on = status.data != null && access(status.data) !== "experiment_off";
  const jobs = useQuery({
    queryKey: ["par2-jobs"],
    queryFn: par2Jobs,
    enabled: on,
    // Every render reads this again, so a new bucket status starts or stops it.
    refetchInterval: (q) =>
      uploading(client.getQueryData<BucketStatus>(bucketKey), q.state.data?.bucket?.pending_uploads ?? 0) ? JOBS_UPLOADS_POLL_MS : false,
  });
  const bucket = on ? jobs.data?.bucket : undefined;
  const transfers = status.data?.transfers;
  const failed = useReadFailed([status, jobs]);
  if (!failed && bucket == null && transfers == null) return null;
  const stored = (objects: Schemas["StoredObjects"]) => t("stats.bucket.objects", { count: objects.objects });
  return (
    <Card
      title={t("stats.bucket.title")}
      description={transfers ? t("stats.bucket.description") : t("stats.bucket.description_offline")}
      action={
        <span role="status" className="text-sm">
          <BucketState status={status.data} />
        </span>
      }
    >
      <div className="space-y-4">
        <ReadFailure query={[status, jobs]} />
        {bucket && <BucketUnreadable bucket={bucket} status={status.data} />}
        <Tiles
          flush
          tiles={[
            [t("stats.bucket.downloaded"), transfers ? bytes(transfers.downloaded_bytes) : "–", t("stats.bucket.downloaded_hint")],
            [t("stats.bucket.uploaded"), transfers ? bytes(transfers.uploaded_bytes) : "–", t("stats.bucket.uploaded_hint")],
            [
              t("stats.bucket.last_success"),
              transfers?.last_success_at != null ? <span title={stamp(transfers.last_success_at)}>{ago(transfers.last_success_at)}</span> : "–",
            ],
            [
              t("stats.bucket.waiting"),
              bucket ? num(bucket.pending_uploads) : "–",
              bucket && bucket.failed_copies > 0 && (
                <span className="text-warning-text">{t("stats.bucket.failed_copies", { count: bucket.failed_copies })}</span>
              ),
            ],
          ]}
        />
        {bucket && (
          <div className="space-y-2">
            <p className="text-muted-foreground text-xs">{t("par2.bucket.referenced")}</p>
            <Tiles
              flush
              tiles={[
                [t("stats.bucket.patches"), bytes(bucket.patches.encoded_bytes), stored(bucket.patches)],
                [t("stats.bucket.indexes"), bytes(bucket.indexes.encoded_bytes), stored(bucket.indexes)],
                [t("stats.bucket.recovery"), bytes(bucket.recovery.encoded_bytes), stored(bucket.recovery)],
                [
                  t("stats.bucket.bucket_only"),
                  num(bucket.bucket_only_articles),
                  t("stats.bucket.bucket_only_sources", { count: bucket.bucket_only_sources }),
                ],
              ]}
            />
          </div>
        )}
      </div>
    </Card>
  );
}
