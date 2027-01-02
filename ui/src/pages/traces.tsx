import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ArrowLeft, ChevronDown, ChevronLeft, ChevronRight, Download, Square } from "lucide-react";
import { Fragment, useMemo, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link, useParams } from "react-router";
import { api, body, type Schemas } from "../api/client";
import { ago, bytes, fixed, nanos, num, pct, stamp, time } from "../format";
import type { MessageKey } from "../i18n";
import { Meter } from "../progress";
import { cn } from "@/lib/utils";
import { Slider } from "@/components/ui/slider";
import { Button } from "@/components/ui/button";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "@/components/ui/dropdown-menu";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Empty, Failure, IconButton, InfoTip, Loading, NotRefreshed, PageHeader, Panel, ReadFailure, Status, Swatch } from "../ui";

// The server sends these untyped (`summary`, JSON lines); they mirror `infinidysk_core::trace`.
type Cause = "link" | "budget" | "permit" | "connection" | "pipeline" | "latency" | "transfer" | "decode" | "disk" | "shared" | "other";
type Summary = {
  events: number;
  dropped: number;
  first_byte_ns: number | null;
  stalls: number;
  stall_ns: number;
  longest_stall_ns: number;
  /** `link` is absent when it is 0. */
  causes: Record<Cause, number>;
  served: number;
  attempts: number;
  failed: number;
  hedges: number;
  hedges_won: number;
  queued_behind: number;
  drained_bytes: number;
  drained_ns: number;
  stall_idle_ns: number;
  cached: number;
  seeks: number;
  client_ns: number;
  // Absent in traces from older servers.
  open_before_ns?: number | null;
  open_reply_ns?: number | null;
  requests?: number;
  requests_failed?: number;
  requests_cancelled?: number;
  requests_pending?: number;
  requests_unmatched?: number;
  first_request_ns?: number | null;
  first_reply_ns?: number | null;
  request_order_ns?: number;
  request_lock_ns?: number;
  request_read_ns?: number;
  longest_order_ns?: number;
  longest_lock_ns?: number;
  longest_read_ns?: number;
  longest_request_ns?: number;
  in_request_ns?: number;
  no_request_ns?: number;
  longest_no_request_ns?: number;
};
type Outcome = "retrieved" | "not_found" | "cancelled" | "parked" | { not_retrieved: string };
type SegmentStep =
  | { step: "queued" }
  | { step: "budgeted" }
  | { step: "bypassed" }
  | { step: "disk_read" }
  | { step: "joined"; flight: number }
  | { step: "permitted"; provider: number }
  | { step: "connected"; provider: number; ahead: number; connection: number }
  | { step: "reading"; provider: number }
  | { step: "receiving"; provider: number }
  | { step: "done"; provider: number; outcome: Outcome; bytes: number; decode_ns: number };
/** What the reader of a torrent file does: it has no segments, and at most two requests run at a time. */
type HostedStep =
  | { step: "link_asked"; request: number }
  | { step: "link_given"; request: number; renewed: boolean }
  | { step: "link_refused"; request: number; reason: string }
  | { step: "sent"; request: number; start: number; end: number }
  | { step: "answered"; request: number }
  | { step: "ended"; request: number; how: "complete" | "parked" | "cancelled" | { failed: string } }
  | { step: "waiting"; offset: number; request?: number }
  | { step: "waited"; ns: number; failed?: string };
type TraceEvent = { at_ns: number } & (
  | { type: "open"; size: number }
  | { type: "seek"; from: number; to: number }
  | { type: "window" | "hedge" | "hedge_won" | "served"; segment: number }
  | { type: "cached"; segment: number; tier: "memory" | "disk" | "shared" }
  | ({ type: "segment"; segment: number; hedge?: boolean } & SegmentStep)
  | ({ type: "hosted" } & HostedStep)
  | { type: "stall"; segment: number; ns: number }
  | { type: "idle"; ns: number }
  | {
      type: "sample";
      in_flight: number;
      ready: number;
      budget_free: number;
      permits_free: number;
      window: number;
      connections: number;
      idle_connections: number;
    }
  | { type: "end"; bytes: number }
  | { type: "dropped"; events: number }
);
type Header = {
  read: Schemas["ReadView"];
  providers: string[];
  summary: Summary;
  dropped: number;
  clock?: { started_unix_ns: number; exported_unix_ns: number; exported_at_ns: number };
  coverage?: string[];
};

/** In the order the chart and the legend show them. */
const causes: { cause: Cause; color: string }[] = [
  { cause: "link", color: "oklch(0.7 0.17 55)" },
  { cause: "budget", color: "oklch(0.62 0.17 300)" },
  { cause: "permit", color: "oklch(0.74 0.15 75)" },
  { cause: "connection", color: "oklch(0.66 0.18 40)" },
  { cause: "pipeline", color: "oklch(0.66 0.11 190)" },
  { cause: "latency", color: "oklch(0.62 0.17 250)" },
  { cause: "transfer", color: "oklch(0.7 0.13 220)" },
  { cause: "decode", color: "oklch(0.68 0.16 145)" },
  { cause: "disk", color: "oklch(0.64 0.12 110)" },
  { cause: "shared", color: "oklch(0.66 0.14 350)" },
  { cause: "other", color: "oklch(0.6 0 0)" },
];
const color = Object.fromEntries(causes.map((c) => [c.cause, c.color])) as Record<Cause, string>;
const causeLabels: Record<Cause, MessageKey> = {
  link: "traces.cause.link",
  budget: "traces.cause.budget",
  permit: "traces.cause.permit",
  connection: "traces.cause.connection",
  pipeline: "traces.cause.pipeline",
  latency: "traces.cause.latency",
  transfer: "traces.cause.transfer",
  decode: "traces.cause.decode",
  disk: "traces.cause.disk",
  shared: "traces.cause.shared",
  other: "traces.cause.other",
};
/** A bar's title in the waterfall, "latency 12 ms": lowercase, so one message per cause. */
const phaseTitles: Record<Cause, MessageKey> = {
  link: "traces.waterfall.phase.link",
  budget: "traces.waterfall.phase.budget",
  permit: "traces.waterfall.phase.permit",
  connection: "traces.waterfall.phase.connection",
  pipeline: "traces.waterfall.phase.pipeline",
  latency: "traces.waterfall.phase.latency",
  transfer: "traces.waterfall.phase.transfer",
  decode: "traces.waterfall.phase.decode",
  disk: "traces.waterfall.phase.disk",
  shared: "traces.waterfall.phase.shared",
  other: "traces.waterfall.phase.other",
};
const causeHints: Record<Cause, MessageKey> = {
  link: "traces.cause.link_hint",
  budget: "traces.cause.budget_hint",
  permit: "traces.cause.permit_hint",
  connection: "traces.cause.connection_hint",
  pipeline: "traces.cause.pipeline_hint",
  latency: "traces.cause.latency_hint",
  transfer: "traces.cause.transfer_hint",
  decode: "traces.cause.decode_hint",
  disk: "traces.cause.disk_hint",
  shared: "traces.cause.shared_hint",
  other: "traces.cause.other_hint",
};

const durations = [15, 30, 60];

/** The tracing switch and the kept traces, for the System page. */
export function Tracing() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const tracing = useQuery({
    queryKey: ["tracing"],
    queryFn: () => body(api.GET("/api/v1/tracing")),
    refetchInterval: 15_000,
  });
  const on = tracing.data?.until != null && tracing.data.until > Date.now();
  const traces = useQuery({
    queryKey: ["traces"],
    queryFn: () => body(api.GET("/api/v1/traces")),
    refetchInterval: (q) => (on || q.state.data?.some((trace) => trace.closed_at == null) ? 3000 : false),
  });
  const set = useMutation({
    mutationFn: (minutes: number) => body(api.PUT("/api/v1/tracing", { body: { minutes } })),
    onSuccess: (data) => client.setQueryData(["tracing"], data),
  });

  return (
    <section className="mb-6">
      <div className="mb-3 flex flex-wrap items-center gap-2">
        <div className="mr-auto">
          <h2 className="font-medium">{t("traces.tracing.title")}</h2>
          <p className="text-muted-foreground text-xs">{t("traces.tracing.description")}</p>
        </div>
        {on ? (
          <>
            <Status tone="primary">
              <span>{t("traces.tracing.until", { time: time(tracing.data!.until!) })}</span>
            </Status>
            <Button variant="outline" size="sm" disabled={set.isPending} onClick={() => set.mutate(0)}>
              <Square />
              {t("traces.tracing.stop")}
            </Button>
          </>
        ) : (
          <div className="flex">
            <Button
              variant="outline"
              size="sm"
              className="rounded-r-none"
              disabled={set.isPending || tracing.isPending}
              onClick={() => set.mutate(durations[0]!)}
            >
              {t("traces.tracing.start", { minutes: fixed(durations[0]!) })}
            </Button>
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <Button
                  variant="outline"
                  size="icon-sm"
                  className="-ml-px rounded-l-none"
                  aria-label={t("traces.tracing.longer")}
                  disabled={set.isPending || tracing.isPending}
                >
                  <ChevronDown />
                </Button>
              </DropdownMenuTrigger>
              <DropdownMenuContent align="end">
                {durations.slice(1).map((m) => (
                  <DropdownMenuItem key={m} onSelect={() => set.mutate(m)}>
                    {t("traces.tracing.start", { minutes: fixed(m) })}
                  </DropdownMenuItem>
                ))}
              </DropdownMenuContent>
            </DropdownMenu>
          </div>
        )}
      </div>
      {set.isError && <Failure error={set.error} />}
      <ReadFailure query={[tracing, traces]} className="mb-3" />
      {traces.isPending ? (
        <Loading />
      ) : !traces.data ? null : traces.data.length === 0 ? (
        <Empty title={t("traces.tracing.empty")}>{on ? t("traces.tracing.empty_on") : t("traces.tracing.empty_off")}</Empty>
      ) : (
        <Panel>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>{t("traces.tracing.file")}</TableHead>
                <TableHead className="hidden w-28 sm:table-cell">{t("traces.tracing.opened")}</TableHead>
                <TableHead className="hidden w-24 text-right md:table-cell">{t("traces.tracing.read")}</TableHead>
                <TableHead className="hidden w-24 text-right md:table-cell">
                  {t("traces.stat.first_byte")} <InfoTip label={t("traces.stat.first_byte_about")}>{t("traces.tracing.first_byte_tip")}</InfoTip>
                </TableHead>
                <TableHead className="w-24 text-right">{t("traces.stat.stalls")}</TableHead>
                <TableHead className="hidden w-24 text-right lg:table-cell">{t("traces.tracing.longest")}</TableHead>
                <TableHead className="w-12">
                  <span className="sr-only">{t("traces.tracing.actions")}</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {traces.data.map((trace) => {
                const s = trace.summary as unknown as Summary;
                return (
                  <TableRow key={trace.id}>
                    <TableCell className="w-full max-w-0">
                      <Link to={`/system/traces/${trace.id}`} className="block truncate font-medium hover:underline" title={trace.path}>
                        {trace.path.split("/").pop()}
                      </Link>
                      <div className="text-muted-foreground text-xs whitespace-normal wrap-anywhere">
                        {trace.delivery === "fuse" ? "FUSE" : "WebDAV"} · {trace.client || t("traces.tracing.unknown_client")}
                        {trace.closed_at == null && <span className="text-primary"> · {t("traces.tracing.open")}</span>}
                      </div>
                    </TableCell>
                    <TableCell className="text-muted-foreground hidden sm:table-cell" title={stamp(trace.opened_at)}>
                      {ago(trace.opened_at)}
                    </TableCell>
                    <TableCell className="hidden text-right tabular-nums md:table-cell">{bytes(trace.served)}</TableCell>
                    <TableCell className="hidden text-right tabular-nums md:table-cell">
                      {s.first_byte_ns == null ? "–" : nanos(s.first_byte_ns)}
                    </TableCell>
                    <TableCell className={cn("text-right tabular-nums", s.stalls > 0 && "text-warning-text")}>
                      {s.stalls > 0 ? `${num(s.stalls)} · ${nanos(s.stall_ns)}` : "0"}
                    </TableCell>
                    <TableCell className="hidden text-right tabular-nums lg:table-cell">{s.stalls > 0 ? nanos(s.longest_stall_ns) : "–"}</TableCell>
                    <TableCell className="text-right">
                      <IconButton label={t("traces.tracing.export")} asChild>
                        <a href={`/api/v1/traces/${trace.id}/export`} download={`trace-${trace.id}.ndjson`}>
                          <Download />
                        </a>
                      </IconButton>
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        </Panel>
      )}
    </section>
  );
}

export function parse(text: string): { header: Header; events: TraceEvent[] } {
  const [first = "{}", ...rest] = text.split("\n").filter(Boolean);
  return { header: JSON.parse(first) as Header, events: rest.map((l) => JSON.parse(l) as TraceEvent) };
}

type Bar = { cause: Cause; start: number; end: number; provider?: number; renewed?: boolean };
/** `asks` is what a torrent file's reader asked for: bytes, a link, or a turn at the file host that never came. */
type Attempt = { provider: number; asks?: [number, number] | "link" | "host"; bars: Bar[]; outcome?: Outcome };
type Row = {
  segment: number;
  first: number;
  last: number;
  waits: Bar[];
  attempts: Attempt[];
  served?: number;
  /** `ns` is the time waited, without the moments between waits that are drawn as one. */
  stalls: { start: number; end: number; ns: number }[];
};

/** One row per segment: its waits before an attempt, then each provider attempt's phases. */
function rows(events: TraceEvent[]): Row[] {
  const bySegment = new Map<number, Row>();
  const open = new Map<number, Bar>();
  const live = new Map<string, Attempt>();
  const row = (segment: number, at: number) => {
    let r = bySegment.get(segment);
    if (!r) {
      r = { segment, first: at, last: at, waits: [], attempts: [], stalls: [] };
      bySegment.set(segment, r);
    }
    r.last = Math.max(r.last, at);
    return r;
  };
  const close = (segment: number, at: number) => {
    const bar = open.get(segment);
    if (bar) {
      bar.end = at;
      row(segment, at).waits.push(bar);
      open.delete(segment);
    }
  };
  for (const e of events) {
    const at = e.at_ns;
    if (e.type === "served") row(e.segment, at).served = at;
    else if (e.type === "stall") row(e.segment, at).stalls.push({ start: at - e.ns, end: at, ns: e.ns });
    else if (e.type === "cached") close(e.segment, at);
    if (e.type !== "segment") continue;
    const r = row(e.segment, at);
    if (e.step === "queued" || e.step === "budgeted" || e.step === "bypassed" || e.step === "disk_read" || e.step === "joined") {
      close(e.segment, at);
      const cause: Cause = e.step === "queued" ? "budget" : e.step === "disk_read" ? "disk" : e.step === "joined" ? "shared" : "permit";
      open.set(e.segment, { cause, start: at, end: at });
      continue;
    }
    const key = `${e.segment}:${e.provider}:${e.hedge ? "h" : ""}`;
    let attempt = live.get(key);
    if (e.step === "permitted" || !attempt) {
      close(e.segment, at);
      attempt = { provider: e.provider, bars: [] };
      r.attempts.push(attempt);
      live.set(key, attempt);
    }
    const last = attempt.bars.at(-1);
    if (last) last.end = at;
    if (e.step === "done") {
      // The tail of the transfer bar was decoding.
      if (last?.cause === "transfer" && e.decode_ns > 0) {
        const split = Math.max(last.start, at - e.decode_ns);
        last.end = split;
        attempt.bars.push({ cause: "decode", start: split, end: at, provider: e.provider });
      }
      attempt.outcome = e.outcome;
      live.delete(key);
      // A failed attempt waits for the next provider's permit.
      if (e.outcome !== "retrieved" && e.outcome !== "cancelled") open.set(e.segment, { cause: "permit", start: at, end: at });
    } else {
      const cause: Cause =
        e.step === "permitted" ? "connection" : e.step === "connected" ? "pipeline" : e.step === "reading" ? "latency" : "transfer";
      attempt.bars.push({ cause, start: at, end: at, provider: e.provider });
    }
  }
  const end = events.at(-1)?.at_ns ?? 0;
  // Waits still open at the end of the trace run to its end.
  for (const [segment, bar] of open) {
    bar.end = end;
    row(segment, end).waits.push(bar);
  }
  for (const a of live.values()) {
    const last = a.bars.at(-1);
    if (last) last.end = end;
  }
  return [...bySegment.values()].sort((a, b) => a.first - b.first || a.segment - b.segment);
}

/** Waits of one request that are closer than this are drawn as one: a slow service makes hundreds. */
const STALL_GAP_NS = 50e6;

/** One row per request for a torrent file, like a segment: its wait for a link, then what the file host did. */
function hostedRows(events: TraceEvent[]): Row[] {
  const byRequest = new Map<number, Row>();
  // The request that the reader waits for. After a jump the one before goes on for a while.
  let row: Row | undefined;
  // Each request is in one phase at a time, and its next step ends that.
  const open = new Map<number, Bar>();
  for (const e of events) {
    // Nobody knows what became of them in the part that was dropped.
    if (e.type === "dropped") {
      open.clear();
      row = undefined;
    }
    if (e.type !== "hosted") continue;
    const at = e.at_ns;
    if (e.step === "waiting") {
      row = (e.request && byRequest.get(e.request)) || row;
      continue;
    }
    if (e.step === "waited") {
      if (!row) continue;
      const start = at - e.ns;
      const stall = row.stalls.at(-1);
      if (stall && start - stall.end < STALL_GAP_NS) {
        stall.end = at;
        stall.ns += e.ns;
      } else row.stalls.push({ start, end: at, ns: e.ns });
      row.first = Math.min(row.first, start);
      continue;
    }
    const known = byRequest.get(e.request);
    const own: Row = known ?? { segment: e.request, first: at, last: at, waits: [], attempts: [], stalls: [] };
    if (!known) byRequest.set(e.request, own);
    // An older one that shows up late was left behind at a jump.
    if (!row || (!known && e.request > row.segment)) row = own;
    own.last = at;
    const before = open.get(e.request);
    if (before) before.end = at;
    open.delete(e.request);
    const attempt = own.attempts.at(-1);
    const begin = (cause: Cause) => {
      const bar: Bar = { cause, start: at, end: at };
      open.set(e.request, bar);
      return bar;
    };
    if (e.step === "link_asked") own.waits.push(begin("link"));
    else if (e.step === "link_given") {
      if (before) before.renewed = e.renewed;
    } else if (e.step === "link_refused") own.attempts.push({ provider: 0, asks: "link", bars: [], outcome: e.reason === "cancelled" ? e.reason : { not_retrieved: e.reason } });
    // A redirect sends the same request again.
    else if (e.step === "sent" && attempt && attempt.outcome === undefined) attempt.bars.push(begin("latency"));
    else if (e.step === "sent") own.attempts.push({ provider: 0, asks: [e.start, e.end], bars: [begin("latency")] });
    else if (e.step === "answered") attempt?.bars.push(begin("transfer"));
    else {
      const outcome = typeof e.how === "object" ? { not_retrieved: e.how.failed } : e.how === "complete" ? "retrieved" : e.how;
      if (attempt && attempt.outcome === undefined) attempt.outcome = outcome;
      else if (typeof outcome === "object") own.attempts.push({ provider: 0, asks: "host", bars: [], outcome });
    }
  }
  for (const bar of open.values()) bar.end = events.at(-1)!.at_ns;
  return [...byRequest.values()].sort((a, b) => a.first - b.first || a.segment - b.segment);
}

const ROWS = 500;

export function TracePage() {
  const { t } = useTranslation();
  const { id } = useParams();
  const trace = useQuery({
    queryKey: ["trace", id],
    queryFn: async () =>
      parse(await body(api.GET("/api/v1/traces/{id}", { params: { path: { id: Number(id) } }, parseAs: "text" }))),
  });
  const read = trace.data?.header.read;

  return (
    <>
      <Link to="/system" className="text-muted-foreground hover:text-foreground mb-3 inline-flex items-center gap-1 text-xs">
        <ArrowLeft className="size-3.5" />
        {t("traces.page.system")}
      </Link>
      <PageHeader
        title={read ? (read.path.split("/").pop() ?? read.path) : t("traces.page.trace")}
        description={read?.path}
        tab={[read?.path.split("/").pop(), t("traces.page.trace"), t("traces.page.system")]}
      >
        <Button variant="outline" size="sm" asChild>
          <a href={`/api/v1/traces/${id}`} download={`trace-${id}.jsonl`}>
            <Download />
            {t("traces.page.json_lines")}
          </a>
        </Button>
        <Button variant="outline" size="sm" asChild title={t("traces.page.export_hint")}>
          <a href={`/api/v1/traces/${id}/export`} download={`trace-${id}.ndjson`}>
            <Download />
            {t("traces.page.export")}
          </a>
        </Button>
      </PageHeader>
      <NotRefreshed query={trace} className="mb-3" />
      {trace.isPending ? <Loading /> : !trace.data ? <Failure error={trace.error} /> : <TraceBody key={id} {...trace.data} />}
    </>
  );
}

type Stat = { id: string; label: string; value: string; warn?: boolean; about?: string; hint?: string };

export function TraceBody({ header, events }: { header: Header; events: TraceEvent[] }) {
  const { t } = useTranslation();
  const { read, summary: s, providers, coverage = [] } = header;
  const hosted = useMemo(() => events.some((e) => e.type === "hosted"), [events]);
  const all = useMemo(() => (hosted ? hostedRows(events) : rows(events)), [events, hosted]);
  const [page, setPage] = useState(0);
  const shown = all.slice(page * ROWS, (page + 1) * ROWS);
  const pages = Math.ceil(all.length / ROWS);
  const opt = (ns: number | null | undefined) => (ns == null ? "–" : nanos(ns));
  const wait = (total = 0, longest = 0) => (total > 0 ? `${nanos(total)} · ${t("traces.stat.longest", { time: nanos(longest) })}` : "–");
  const requests = s.requests ?? 0;
  const stats: Stat[] = [
    {
      id: "client",
      label: t("traces.stat.client"),
      value: `${read.delivery === "fuse" ? "FUSE" : "WebDAV"} · ${read.client || t("traces.stat.unknown_client")}`,
    },
    { id: "read", label: t("traces.stat.read"), value: t("traces.stat.read_of", { read: bytes(read.served), size: bytes(read.size) }) },
    {
      id: "first-byte",
      label: t("traces.stat.first_byte"),
      value: opt(s.first_byte_ns),
      about: t("traces.stat.first_byte_about"),
      hint: t("traces.stat.first_byte_hint"),
    },
    {
      id: "stalls",
      label: t("traces.stat.stalls"),
      value: s.stalls > 0 ? `${num(s.stalls)} · ${nanos(s.stall_ns)}` : t("traces.stat.no_stalls"),
      warn: s.stalls > 0,
    },
    { id: "longest-stall", label: t("traces.stat.longest_stall"), value: s.stalls > 0 ? nanos(s.longest_stall_ns) : "–" },
    {
      id: "served",
      label: t("traces.stat.served"),
      value: s.cached > 0 ? `${num(s.served)} · ${t("traces.stat.cached", { count: s.cached })}` : num(s.served),
    },
    {
      id: "attempts",
      label: t("traces.stat.attempts"),
      value: s.failed > 0 ? `${num(s.attempts)} · ${t("traces.stat.failed", { count: s.failed })}` : num(s.attempts),
      warn: s.failed > 0,
    },
    {
      id: "hedges",
      label: hosted ? t("traces.hosted.seeks") : t("traces.stat.hedges"),
      value: hosted ? num(s.seeks) : `${t("traces.stat.hedges_won", { won: s.hedges_won, hedges: s.hedges })} · ${num(s.seeks)}`,
    },
    { id: "drained", label: t("traces.stat.drained"), value: s.drained_bytes > 0 ? `${bytes(s.drained_bytes)} · ${nanos(s.drained_ns)}` : "–" },
    {
      id: "between",
      label: t("traces.stat.between"),
      value: s.client_ns > 0 ? nanos(s.client_ns) : "–",
      about: t("traces.stat.between_about"),
      hint: t("traces.stat.between_hint"),
    },
  ];
  if (s.open_before_ns != null) {
    stats.push(
      {
        id: "open-before",
        label: t("traces.stat.open_before"),
        value: opt(s.open_before_ns),
        about: t("traces.stat.open_before_about"),
        hint: t("traces.stat.open_before_hint"),
      },
      {
        id: "open-reply",
        label: t("traces.stat.open_reply"),
        value: opt(s.open_reply_ns),
        about: t("traces.stat.open_reply_about"),
        hint: t("traces.stat.open_reply_hint"),
      },
    );
  }
  if (requests > 0) {
    const failed = s.requests_failed ?? 0;
    const cancelled = s.requests_cancelled ?? 0;
    const pending = s.requests_pending ?? 0;
    stats.push(
      {
        id: "requests",
        label: t("traces.stat.requests"),
        value: [
          num(requests),
          failed > 0 && t("traces.stat.failed", { count: failed }),
          cancelled > 0 && t("traces.stat.cancelled", { count: cancelled }),
          pending > 0 && t("traces.stat.pending", { count: pending }),
        ]
          .filter(Boolean)
          .join(" · "),
        warn: failed + pending > 0,
      },
      {
        id: "first-request",
        label: t("traces.stat.first_request"),
        value: opt(s.first_request_ns),
        about: t("traces.stat.first_request_about"),
        hint: t("traces.stat.first_request_hint"),
      },
      {
        id: "first-reply",
        label: t("traces.stat.first_reply"),
        value: opt(s.first_reply_ns),
        about: t("traces.stat.first_reply_about"),
        hint: t("traces.stat.first_reply_hint"),
      },
      {
        id: "ordering",
        label: t("traces.stat.ordering"),
        value: wait(s.request_order_ns, s.longest_order_ns),
        about: t("traces.stat.ordering_about"),
        hint: t("traces.stat.ordering_hint"),
      },
      {
        id: "lock",
        label: t("traces.stat.lock"),
        value: wait(s.request_lock_ns, s.longest_lock_ns),
        about: t("traces.stat.lock_about"),
        hint: t("traces.stat.lock_hint"),
      },
      {
        id: "reader",
        label: t("traces.stat.reader"),
        value: wait(s.request_read_ns, s.longest_read_ns),
        about: t("traces.stat.reader_about"),
        hint: hosted ? t("traces.hosted.reader_hint") : t("traces.stat.reader_hint"),
      },
      {
        id: "no-request",
        label: t("traces.stat.no_request"),
        value: wait(s.no_request_ns, s.longest_no_request_ns),
        about: t("traces.stat.no_request_about"),
        hint: t("traces.stat.no_request_hint"),
      },
    );
  }
  const samples = useMemo(() => events.filter((e) => e.type === "sample"), [events]);

  return (
    <>
      {s.dropped > 0 && (
        <p className="text-warning-text mb-3 text-xs">{t("traces.dropped", { count: s.dropped })}</p>
      )}
      <dl className="bg-card mb-6 grid grid-cols-2 gap-px overflow-hidden rounded-lg border sm:grid-cols-4">
        {/* A torrent file has no segments and drains nothing. */}
        {stats.filter(({ id }) => !hosted || (id !== "served" && id !== "drained")).map(({ id, label, value, warn, about, hint }) => (
          <div key={id} className="bg-card p-3 outline outline-border">
            <dt className="text-muted-foreground flex items-center gap-1 text-xs">
              {label}
              {about && hint && <InfoTip label={about}>{hint}</InfoTip>}
            </dt>
            {/* Wraps rather than truncates: the full client and request breakdown are only here. */}
            <dd className={cn("mt-0.5 font-medium tabular-nums wrap-anywhere", warn && "text-warning-text")}>{value}</dd>
          </div>
        ))}
      </dl>
      {coverage.length > 0 && (
        // The server writes these notes.
        <ul lang="en" className="text-muted-foreground mb-6 list-disc space-y-1 pl-5 text-xs">
          {coverage.map((note) => (
            <li key={note}>{note}</li>
          ))}
        </ul>
      )}
      {s.stall_ns > 0 && <Attribution summary={s} hosted={hosted} />}
      {samples.length > 0 && <Samples samples={samples} />}
      <section>
        <div className="mb-3 flex flex-wrap items-center gap-3">
          <div className="mr-auto">
            <h2 className="font-medium">{hosted ? t("traces.hosted.title") : t("traces.segments.title")}</h2>
            {hosted && <p className="text-muted-foreground text-xs">{t("traces.hosted.description")}</p>}
          </div>
          <Legend hosted={hosted} />
        </div>
        {all.length === 0 ? !hosted && (
          <Empty title={t("traces.segments.empty")}>{t("traces.segments.empty_description")}</Empty>
        ) : (
          <>
            <Waterfall rows={shown} providers={providers} hosted={hosted} />
            {pages > 1 && (
              <div className="mt-4 flex items-center justify-end gap-2">
                <span className="text-muted-foreground mr-2 tabular-nums">
                  {t("traces.segments.page", { page: page + 1, pages })}
                </span>
                <Button variant="outline" size="sm" disabled={page === 0} onClick={() => setPage(page - 1)}>
                  <ChevronLeft />
                  {t("common.pager.previous")}
                </Button>
                <Button variant="outline" size="sm" disabled={page + 1 >= pages} onClick={() => setPage(page + 1)}>
                  {t("common.pager.next")}
                  <ChevronRight />
                </Button>
              </div>
            )}
          </>
        )}
      </section>
    </>
  );
}

function Attribution({ summary, hosted }: { summary: Summary; hosted: boolean }) {
  const { t } = useTranslation();
  const { link = 0, latency, transfer, other } = summary.causes;
  return (
    <section className="mb-6">
      <h2 className="mb-1 font-medium">{t("traces.attribution.title")}</h2>
      <p className="text-muted-foreground mb-3 text-xs">
        {hosted
          ? t("traces.hosted.split", {
              total: nanos(summary.stall_ns),
              link: nanos(link),
              latency: nanos(latency),
              transfer: nanos(transfer),
              other: nanos(other),
            })
          : t("traces.attribution.description")}
      </p>
      <Meter
        className="h-3"
        parts={causes
          .filter(({ cause }) => summary.causes[cause] > 0)
          .map(({ cause }) => ({
            id: cause,
            percent: (summary.causes[cause] / summary.stall_ns) * 100,
            color: color[cause],
            title: t("traces.attribution.bar", { cause: t(causeLabels[cause]), time: nanos(summary.causes[cause]) }),
          }))}
      />
      <ul className="mt-3 grid grid-cols-2 gap-x-6 gap-y-1.5 sm:grid-cols-3">
        {causes
          .filter(({ cause }) => summary.causes[cause] > 0)
          .map(({ cause }) => (
            <li key={cause} className="flex items-baseline gap-2" title={hosted ? undefined : t(causeHints[cause])}>
              <Swatch color={color[cause]} />
              <span>{t(causeLabels[cause])}</span>
              <span className="text-muted-foreground ml-auto tabular-nums">
                {nanos(summary.causes[cause])} · {pct(Math.round((summary.causes[cause] / summary.stall_ns) * 100))}
              </span>
            </li>
          ))}
      </ul>
    </section>
  );
}

type Sample = Extract<TraceEvent, { type: "sample" }>;

// Samples depend on reader polls and stalls. Allow a second of drift between
// regular polls without showing a gap.
const SAMPLE_GAP_NS = 2e9;

/** Keep the low point, the peak and any sampling gap of each interval, even on a phone. */
function samplePlot(samples: Sample[]) {
  const start = samples[0]!.at_ns;
  const last = samples.at(-1)!;
  const width = Math.max(SAMPLE_GAP_NS, Math.ceil((last.at_ns - start + 1) / 96));
  const bucket = (x: Sample) => Math.floor((x.at_ns - start) / width);
  const count = bucket(last) + 1;
  const bars = Array<{ ready: number; total: number } | null>(count).fill(null);
  // On a long read an interval can hold both samples and a gap, so its bar cannot show the gap.
  const unsampled = Array<boolean>(count).fill(false);
  const gaps = { count: 0, longest: 0, at: 0 };
  let low = 0;
  let peak = 0;
  samples.forEach((x, i) => {
    const index = bucket(x);
    const total = x.ready + x.in_flight;
    const bar = (bars[index] ??= { ready: x.ready, total });
    bar.ready = Math.min(bar.ready, x.ready);
    bar.total = Math.max(bar.total, total);
    if (x.ready < samples[low]!.ready) low = i;
    peak = Math.max(peak, total);
    const before = samples[i - 1];
    const gap = before ? x.at_ns - before.at_ns : 0;
    if (before && gap > SAMPLE_GAP_NS) {
      unsampled.fill(true, bucket(before), Math.ceil((x.at_ns - start) / width));
      gaps.count += 1;
      if (gap > gaps.longest) {
        gaps.longest = gap;
        gaps.at = before.at_ns;
      }
    }
  });
  return { bars, unsampled, gaps, low, peak, bucket };
}

/** The overview shows the range. The scrubber steps through individual samples. */
function Samples({ samples }: { samples: Sample[] }) {
  const { t } = useTranslation();
  const { bars, unsampled, gaps, low, peak, bucket } = useMemo(() => samplePlot(samples), [samples]);
  const min = samples[low]!;
  const [selected, setSelected] = useState(min.at_ns);
  const [sliding, setSliding] = useState(false);
  const found = samples.findIndex((sample) => sample.at_ns === selected);
  const index = found < 0 ? low : found;
  const x = samples[index]!;
  const previous = samples[index - 1];
  const next = samples[index + 1];
  const detail = t("traces.samples.bar", {
    at: nanos(x.at_ns),
    ready: x.ready,
    in_flight: x.in_flight,
    window: x.window,
    idle: x.idle_connections,
    connections: x.connections,
    permits: x.permits_free,
    budget: bytes(x.budget_free),
  });
  return (
    <section className="mb-6">
      <h2 className="mb-1 font-medium">{t("traces.samples.title")}</h2>
      <p className="text-muted-foreground mb-3 text-xs">
        {t("traces.samples.range", { ready: min.ready, at: nanos(min.at_ns), peak, count: min.permits_free, budget: bytes(min.budget_free) })}
      </p>
      <div aria-hidden className="bg-card rounded-lg border p-1 forced-color-adjust-none">
        <div data-testid="sample-plot" className="flex h-13.5 gap-px">
          {bars.map((bar, i) => bar ? (
            <div key={i} className="relative flex-1">
              {bar.total > 0 && (
                <div className="bg-primary/30 border-primary absolute inset-x-0 bottom-0 border-t-2" style={{ height: `${(bar.total / peak) * 100}%` }} />
              )}
              {bar.ready === 0 ? (
                <div className="bg-destructive absolute inset-x-0 -bottom-1 h-0.5" />
              ) : (
                <div className="bg-primary absolute inset-x-0 bottom-0" style={{ height: `${(bar.ready / peak) * 100}%` }} />
              )}
              {i === bucket(x) && <div className="bg-foreground absolute inset-x-0 -top-1 h-0.5" />}
            </div>
          ) : <div key={i} className="flex-1" />)}
        </div>
        {gaps.count > 0 && (
          <div data-testid="sample-gaps" className="mt-1.5 flex h-0.5 gap-px">
            {unsampled.map((gap, i) => (
              <div key={i} className="flex-1">{gap && <div className="bg-muted-foreground h-full" />}</div>
            ))}
          </div>
        )}
      </div>
      {gaps.count > 0 && (
        <p className="text-muted-foreground mt-2 text-xs">
          {t("traces.samples.gaps", { count: gaps.count, longest: nanos(gaps.longest), at: nanos(gaps.at) })}
        </p>
      )}
      {samples.length > 1 && (
        <div className="mt-2 flex items-center gap-4">
          <IconButton
            label={t("traces.samples.previous")}
            aria-disabled={!previous}
            className="aria-disabled:*:opacity-50"
            onClick={() => previous && setSelected(previous.at_ns)}
          >
            <ChevronLeft />
          </IconButton>
          <Slider
            aria-label={t("traces.samples.title")}
            aria-valuetext={detail}
            stops={samples.map((sample) => sample.at_ns)}
            value={[x.at_ns]}
            onFocus={() => setSliding(true)}
            onBlur={() => setSliding(false)}
            onValueChange={([at]) => setSelected(at!)}
          />
          <IconButton
            label={t("traces.samples.next")}
            aria-disabled={!next}
            className="aria-disabled:*:opacity-50"
            onClick={() => next && setSelected(next.at_ns)}
          >
            <ChevronRight />
          </IconButton>
        </div>
      )}
      <p className="mt-2 text-xs tabular-nums" aria-live={sliding ? "off" : "polite"}>{detail}</p>
    </section>
  );
}

function Legend({ hosted }: { hosted: boolean }) {
  const { t } = useTranslation();
  const shown = (cause: Cause) => (hosted ? cause === "link" || cause === "latency" || cause === "transfer" : cause !== "link" && cause !== "other");
  return (
    <ul className="text-muted-foreground flex flex-wrap gap-x-3 gap-y-1 text-xs">
      {causes
        .filter(({ cause }) => shown(cause))
        .map(({ cause }) => (
          <li key={cause} className="inline-flex items-center gap-1.5" title={hosted && cause !== "link" ? undefined : t(causeHints[cause])}>
            <Swatch color={color[cause]} className="w-3 rounded-sm" />
            {t(causeLabels[cause])}
          </li>
        ))}
      <li className="inline-flex items-center gap-1.5">
        <Swatch className="bg-destructive/25 w-3 rounded-sm" />
        {t("traces.legend.stall")}
      </li>
      {!hosted && (
        <li className="inline-flex items-center gap-1.5">
          <Swatch className="bg-foreground w-0.5 rounded-none" />
          {t("traces.legend.served")}
        </li>
      )}
    </ul>
  );
}

const outcomeLabels: Record<Exclude<Outcome, object>, MessageKey> = {
  retrieved: "traces.outcome.retrieved",
  not_found: "traces.outcome.not_found",
  cancelled: "traces.outcome.cancelled",
  parked: "traces.outcome.parked",
};

function Waterfall({ rows, providers, hosted }: { rows: Row[]; providers: string[]; hosted: boolean }) {
  const { t } = useTranslation();
  // Rows whose timings show as text. Hover titles alone are out of reach for keyboard and touch.
  const [expanded, setExpanded] = useState<ReadonlySet<number>>(new Set());
  const toggle = (segment: number) =>
    setExpanded((old) => {
      const next = new Set(old);
      if (!next.delete(segment)) next.add(segment);
      return next;
    });
  const start = Math.min(...rows.map((r) => r.first));
  const end = Math.max(...rows.map((r) => Math.max(r.last, ...r.stalls.map((s) => s.end))));
  const span = Math.max(end - start, 1);
  const pos = (a: number, b: number) => ({
    left: `${((a - start) / span) * 100}%`,
    width: `max(1px, ${((b - a) / span) * 100}%)`,
  });
  const name = ({ provider: p, asks }: Attempt) => {
    if (asks === "link") return t("traces.cause.link");
    if (asks === "host") return t("traces.hosted.not_sent");
    return asks ? `${bytes(asks[0])} – ${bytes(asks[1])}` : (providers[p] ?? t("traces.waterfall.provider", { index: p }));
  };
  const title = (b: Bar) => t(b.renewed ? "traces.waterfall.phase.link_renewed" : phaseTitles[b.cause], { time: nanos(b.end - b.start) });
  const outcome = (o?: Outcome) =>
    o === undefined
      ? t("traces.outcome.unfinished")
      : typeof o === "string"
        ? t(outcomeLabels[o])
        : // The server writes the reason.
          t("traces.outcome.failed", { reason: o.not_retrieved });
  const phase = (b: Bar) => (
    <span className="inline-flex items-center gap-1.5">
      <Swatch color={color[b.cause]} className="w-3 rounded-sm" />
      {title(b)}
    </span>
  );

  return (
    <Panel className="font-mono text-[11px]">
      <div className="text-muted-foreground flex border-b px-3 py-1.5">
        <span className="w-16 shrink-0">{hosted ? t("traces.hosted.column") : t("traces.waterfall.segment")}</span>
        <div className="flex flex-1 justify-between tabular-nums">
          <span>{nanos(start)}</span>
          <span>{nanos(start + span / 2)}</span>
          <span>{nanos(end)}</span>
        </div>
      </div>
      <ul className="divide-y">
        {rows.map((r) => {
          const open = expanded.has(r.segment);
          return (
            <li key={r.segment}>
              <button
                type="button"
                aria-expanded={open}
                aria-label={hosted ? t("traces.hosted.row", { request: r.segment }) : t("traces.waterfall.row", { segment: r.segment })}
                onClick={() => toggle(r.segment)}
                className="hover:bg-muted/40 focus-visible:outline-ring flex w-full items-center px-3 py-0.5 text-left focus-visible:outline-2 focus-visible:-outline-offset-2"
              >
                <span className="text-muted-foreground flex w-16 shrink-0 items-center gap-0.5 tabular-nums">
                  <ChevronRight className={cn("size-3 shrink-0 transition-transform", open && "rotate-90")} aria-hidden />
                  {r.segment}
                </span>
                <span className="forced-colors:bg-card relative block flex-1 forced-color-adjust-none" style={{ height: `${Math.max(1, r.attempts.length) * 6 + 4}px` }}>
                  {r.stalls.map((st, i) => (
                    <span
                      key={`s${i}`}
                      className="bg-destructive/25 absolute inset-y-0"
                      style={pos(st.start, st.end)}
                      title={t("traces.waterfall.stalled", { time: nanos(st.ns) })}
                    />
                  ))}
                  {r.waits.map((b, i) => (
                    <span
                      key={`w${i}`}
                      className="absolute top-0.5 h-1 rounded-sm"
                      style={{ ...pos(b.start, b.end), background: color[b.cause] }}
                      title={title(b)}
                    />
                  ))}
                  {r.attempts.map((a, j) =>
                    a.bars.map((b, i) => (
                      <span
                        key={`a${j}-${i}`}
                        className={cn("absolute h-1 rounded-sm", a.outcome !== undefined && a.outcome !== "retrieved" && "opacity-50")}
                        style={{ ...pos(b.start, b.end), top: `${j * 6 + 2}px`, background: color[b.cause] }}
                        title={`${name(a)} · ${title(b)} · ${outcome(a.outcome)}`}
                      />
                    )),
                  )}
                  {r.served !== undefined && (
                    <span
                      className="bg-foreground absolute inset-y-0 w-0.5"
                      style={{ left: pos(r.served, r.served).left }}
                      title={t("traces.waterfall.served", { time: nanos(r.served) })}
                    />
                  )}
                </span>
              </button>
              {open && (
                <div className="text-muted-foreground space-y-1 pt-0.5 pr-3 pb-2 pl-[4.75rem] tabular-nums">
                  {r.stalls.map((st, i) => (
                    <p key={`s${i}`} className="text-destructive">
                      {t("traces.waterfall.stalled", { time: nanos(st.ns) })}
                    </p>
                  ))}
                  {r.waits.length > 0 && (
                    <p className="flex flex-wrap gap-x-3 gap-y-0.5">
                      {r.waits.map((b, i) => (
                        <Fragment key={i}>{phase(b)}</Fragment>
                      ))}
                    </p>
                  )}
                  {r.attempts.map((a, j) => (
                    <p key={j} className="flex flex-wrap gap-x-3 gap-y-0.5">
                      <span className="text-foreground min-w-0 wrap-anywhere">{name(a)}</span>
                      {a.bars.map((b, i) => (
                        <Fragment key={i}>{phase(b)}</Fragment>
                      ))}
                      <span className={cn("min-w-0 wrap-anywhere", a.outcome !== undefined && a.outcome !== "retrieved" && "text-warning-text")}>
                        {typeof a.outcome === "object" ? (
                          <Trans
                            i18nKey="traces.outcome.failed_server"
                            values={{ reason: a.outcome.not_retrieved }}
                            components={{ server: <span lang="en" className="break-words" /> }}
                          />
                        ) : (
                          outcome(a.outcome)
                        )}
                      </span>
                    </p>
                  ))}
                  {r.served !== undefined && <p>{t("traces.waterfall.served", { time: nanos(r.served) })}</p>}
                </div>
              )}
            </li>
          );
        })}
      </ul>
    </Panel>
  );
}
