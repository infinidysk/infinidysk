import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Archive, ArrowUp, Cpu, Database, Download, ExternalLink, HardDrive, Info, Loader2, MemoryStick, Pause, Play, Search, Tag, type LucideIcon } from "lucide-react";
import { type CSSProperties, Fragment, useDeferredValue, useEffect, useMemo, useRef, useState, type ReactNode, type RefObject } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link, useSearchParams } from "react-router";
import { api, body, HttpError, type Schemas } from "../api/client";
import { ago, buildChannel, bytes, clock, fixed, stamp } from "../format";
import type { MessageKey } from "../i18n";
import { useLive } from "../live-sample";
import { jobTitles } from "../maintenance";
import { cn } from "@/lib/utils";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Textarea } from "@/components/ui/textarea";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { Meter } from "../progress";
import { Empty, Failure, Field, IconButton, InfoTip, Loading, NotRefreshed, PageHeader, Panel, ReadFailure, Status, Swatch, Toggle } from "../ui";
import { UpdateMethod, UpdateNotice, useUpdate } from "../update";
import { ReleaseNotesDialog, WhatsNewReopenDialog } from "../whats-new";
import { ImportReportDialog } from "./overview";
import { PinList } from "../pins";
import { Tracing } from "./traces";

type Level = Schemas["Level"];

const levels: { level: Level; label: MessageKey }[] = [
  { level: "error", label: "system.logs.level.error" },
  { level: "warn", label: "system.logs.level.warn" },
  { level: "info", label: "system.logs.level.info" },
  { level: "debug", label: "system.logs.level.debug" },
];

const tone: Record<Level, string> = {
  error: "text-destructive",
  warn: "text-warning-text",
  info: "",
  debug: "text-muted-foreground",
  trace: "text-muted-foreground",
};

const LOG_ROWS = 50;

export function System() {
  const { t } = useTranslation();
  const status = useQuery({
    queryKey: ["status"],
    queryFn: () => body(api.GET("/api/v1/status")),
    refetchInterval: 10_000,
  });
  const update = useUpdate();
  const live = useLive();

  return (
    <>
      <PageHeader title={t("system.title")} description={t("system.description")}>
        {status.data?.api_docs && (
          <Button variant="outline" size="sm" asChild>
            <a href="/api/v1/docs" target="_blank" rel="noreferrer">
              <ExternalLink />
              {t("system.api_docs")}
            </a>
          </Button>
        )}
        <SupportPack />
      </PageHeader>
      <UpdateNotice />
      <NotRefreshed query={[status, update]} className="mb-3" />
      {!update.data && <ReadFailure query={update} className="mb-3" />}
      {/* A lone last card spans the row instead of leaving a hole. */}
      <div className="mb-6 grid gap-4 lg:grid-cols-2 lg:[&>:last-child:nth-child(odd)]:col-span-2">
        {status.isPending ? (
          <Loading />
        ) : !status.data ? (
          <Failure error={status.error} />
        ) : (
          <>
            <Version status={status.data} />
            <Card icon={HardDrive}>
              <div className="flex flex-wrap items-center gap-x-3">
                <Status tone={!status.data.mount.enabled ? "muted" : status.data.mount.mounted ? "success" : "warning"}>
                  <span className="font-medium">
                    {!status.data.mount.enabled
                      ? t("system.mount.off")
                      : status.data.mount.mounted
                        ? t("system.mount.mounted")
                        : t("system.mount.not_mounted")}
                  </span>
                </Status>
                <span className="text-muted-foreground truncate font-mono text-xs" title={status.data.mount.dir}>
                  {status.data.mount.dir}
                </span>
              </div>
              {status.data.mount.reason && (
                <p lang="en" className="text-muted-foreground mt-0.5">
                  {status.data.mount.reason}
                </p>
              )}
            </Card>
          </>
        )}
        <Resources live={live.data} />
        {status.data?.disk_cache && <DiskCache cache={status.data.disk_cache} />}
        <Leftovers />
      </div>
      <Tracing />
      <Logs />
    </>
  );
}

function Version({ status }: { status: Schemas["Status"] }) {
  const { t } = useTranslation();
  const report = useQuery({ queryKey: ["upgrade", "report"], queryFn: () => body(api.GET("/api/v1/upgrade/report")) }).data?.report;
  const [open, setOpen] = useState(false);
  const [notes, setNotes] = useState(false);
  const [whatsNew, setWhatsNew] = useState(false);
  return (
    <Card icon={Tag}>
      <div className="flex flex-wrap items-baseline gap-x-3">
        <span className="font-medium">{t("system.version.name", { version: status.build ?? status.version })}</span>
        {status.build && <Badge variant="outline">{buildChannel(status.build)}</Badge>}
        {status.build && <span className="text-muted-foreground text-xs">{t("system.version.built_after", { version: status.version })}</span>}
        {status.commit && <span className="text-muted-foreground font-mono text-xs">{status.commit.slice(0, 7)}</span>}
      </div>
      <div className="mt-0.5 flex flex-wrap items-center gap-x-4 gap-y-1.5">
        <UpdateMethod />
        {!status.build && (
          <>
            <Button variant="link" size="sm" className="relative h-auto p-0 after:absolute after:-inset-x-2 after:-inset-y-1" onClick={() => setWhatsNew(true)}>
              {t("system.version.whats_new", { version: status.version })}
            </Button>
            <WhatsNewReopenDialog
              version={status.version}
              open={whatsNew}
              onOpenChange={setWhatsNew}
              onAllNotes={() => {
                setWhatsNew(false);
                setNotes(true);
              }}
            />
          </>
        )}
        <Button variant="link" size="sm" className="px-0" onClick={() => setNotes(true)}>
          {t("system.version.release_notes")}
        </Button>
        <ReleaseNotesDialog installed={status.build ? undefined : status.version} open={notes} onOpenChange={setNotes} />
        {report && (
          <>
            <Button variant="link" size="sm" className="px-0" onClick={() => setOpen(true)}>
              {t("system.version.import_report")}
            </Button>
            <ImportReportDialog text={report} open={open} onOpenChange={setOpen} />
          </>
        )}
      </div>
    </Card>
  );
}

function SupportPack() {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [note, setNote] = useState("");
  const [traces, setTraces] = useState(false);
  const kept = useQuery({ queryKey: ["traces"], queryFn: () => body(api.GET("/api/v1/traces")), enabled: open });
  const count = kept.data?.length ?? 0;
  const pack = useMutation({
    mutationFn: async () => {
      const { data, error, response } = await api.POST("/api/v1/support-pack", {
        body: { note: note.trim() || null, include_traces: traces && count > 0 },
        parseAs: "blob",
      });
      if (!response.ok || !data) {
        throw new HttpError(response.status, (error as { error?: string } | undefined)?.error ?? response.statusText, undefined, true);
      }
      const name = /filename="([^"]+)"/.exec(response.headers.get("Content-Disposition") ?? "")?.[1];
      const a = document.createElement("a");
      a.href = URL.createObjectURL(data);
      a.download = name ?? "infinidysk-support.zip";
      a.click();
      URL.revokeObjectURL(a.href);
    },
    onSuccess: () => setOpen(false),
  });
  return (
    <Dialog
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        if (!next) pack.reset();
      }}
    >
      <Button variant="outline" size="sm" onClick={() => setOpen(true)}>
        <Download />
        {t("system.support.download")}
      </Button>
      <DialogContent>
        <form
          className="grid gap-4"
          onSubmit={(e) => {
            e.preventDefault();
            pack.mutate();
          }}
        >
          <DialogHeader>
            <DialogTitle>{t("system.support.download")}</DialogTitle>
            <DialogDescription>{t("system.support.contents")}</DialogDescription>
          </DialogHeader>
          <Field id="support-note" label={t("system.support.note")} hint={t("system.support.note_hint")}>
            <Textarea id="support-note" rows={4} maxLength={10000} value={note} onChange={(e) => setNote(e.target.value)} />
          </Field>
          <Toggle
            id="support-traces"
            label={t("system.support.traces")}
            hint={count > 0 ? t("system.support.traces_kept", { count }) : kept.data && t("system.support.no_traces")}
            checked={traces && count > 0}
            disabled={count === 0}
            onChange={setTraces}
          />
          <p className="text-muted-foreground flex gap-2 text-xs">
            <Info className="mt-px size-3.5 shrink-0" />
            {t("system.support.privacy_note")}
          </p>
          <ReadFailure query={kept} modal />
          {pack.isError && <Failure error={pack.error} />}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={() => setOpen(false)}>
              {t("common.cancel")}
            </Button>
            <Button disabled={pack.isPending}>
              {pack.isPending ? <Loader2 className="animate-spin" /> : <Download />}
              {t("system.support.download")}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

function Card({ icon: Icon, children }: { icon: LucideIcon; children: ReactNode }) {
  return (
    <Panel className="flex items-center gap-4 p-4">
      <div className="bg-muted hidden size-9 shrink-0 place-items-center rounded-md sm:grid">
        <Icon className="text-muted-foreground size-4" />
      </div>
      <div className="min-w-0 flex-1">{children}</div>
    </Panel>
  );
}

const notCounted: Record<Schemas["LeftoverReason"], MessageKey> = {
  live_data: "system.leftovers.not_counted.live_data",
  symlink: "system.leftovers.not_counted.symlink",
  unreadable: "system.leftovers.not_counted.unreadable",
  changed: "system.leftovers.not_counted.changed",
};

/** 1.x data an upgraded install no longer reads; measured once per start unless refreshed. */
function Leftovers() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const view = useQuery({ queryKey: ["upgrade", "leftovers"], queryFn: () => body(api.GET("/api/v1/upgrade/leftovers")) });
  const measure = useMutation({
    mutationFn: () => body(api.POST("/api/v1/upgrade/leftovers/scan")),
    onSuccess: (next) => client.setQueryData(["upgrade", "leftovers"], next),
    // The server keeps a measurement whose request failed, so the next GET may have it.
    onError: () => client.invalidateQueries({ queryKey: ["upgrade", "leftovers"] }),
  });
  const v = view.data;
  const unmeasured = !!v?.imported && !v.scan && !v.scan_error;
  const { mutate, isIdle } = measure;
  useEffect(() => {
    if (unmeasured && isIdle) mutate();
  }, [unmeasured, isIdle, mutate]);
  if (!v?.imported || v.scan?.gone) return null;
  const scan = v.scan;
  const measured = scan?.items.filter((i) => i.status === "present") ?? [];
  const skipped = scan?.items.filter((i) => i.status === "not_assessed") ?? [];
  const partial = measured.some((i) => !i.complete);
  const paths = (items: Schemas["Leftover"][]) => (
    <ul className="mt-1.5 space-y-0.5 text-xs">
      {items.map((i) => (
        <li key={i.path} className="flex flex-wrap items-baseline justify-between gap-x-3">
          <span className="min-w-0 truncate font-mono" title={i.path}>
            {i.path}
          </span>
          <span className="text-muted-foreground tabular-nums">
            {i.reason
              ? t(notCounted[i.reason])
              : i.complete
                ? bytes(i.bytes ?? 0)
                : t("system.leftovers.or_more", { size: bytes(i.bytes ?? 0) })}
          </span>
        </li>
      ))}
    </ul>
  );
  return (
    <Card icon={Archive}>
      <div className="flex flex-wrap items-baseline justify-between gap-x-3">
        <span className="font-medium">{t("system.leftovers.title")}</span>
        <span className="text-muted-foreground tabular-nums">
          {measure.isPending ? (
            <span className="flex items-center gap-1.5">
              <Loader2 className="text-primary size-3.5 animate-spin" />
              {t("system.leftovers.measuring")}
            </span>
          ) : scan ? (
            t("system.leftovers.estimate", { size: bytes(scan.bytes) })
          ) : (
            "–"
          )}
        </span>
      </div>
      {v.in_use ? (
        <p className="text-warning-text mt-0.5">
          <Trans i18nKey="system.leftovers.in_use" values={{ reason: v.in_use }} components={{ reason: <span lang="en" /> }} />
        </p>
      ) : (
        measured.length > 0 && (
          <p className="text-muted-foreground mt-0.5">{t("system.leftovers.unused")}</p>
        )
      )}
      {measured.length > 0 && paths(measured)}
      {skipped.length > 0 && (
        <>
          <p className="text-muted-foreground mt-1.5">{t("system.leftovers.skipped")}</p>
          {paths(skipped)}
        </>
      )}
      <div className="text-muted-foreground mt-1.5 space-y-1 text-xs">
        <p>{t("system.leftovers.paths")}</p>
        {partial && <p>{t("system.leftovers.partial")}</p>}
        {v.source === "postgres" && <p>{t("system.leftovers.postgres")}</p>}
        {v.scan_error && (
          <p className="text-warning-text">
            {v.scan_failed_at_ms ? (
              <Trans
                i18nKey="system.leftovers.failed_at"
                values={{ time: stamp(v.scan_failed_at_ms), error: v.scan_error }}
                components={{ error: <span lang="en" /> }}
              />
            ) : (
              <Trans i18nKey="system.leftovers.failed" values={{ error: v.scan_error }} components={{ error: <span lang="en" /> }} />
            )}
          </p>
        )}
        {measure.isError && <Failure error={measure.error} />}
        <p className="flex flex-wrap items-center gap-x-3">
          {scan && <span>{t("system.leftovers.measured", { time: ago(scan.at_ms) })}</span>}
          <Button variant="link" size="sm" className="px-0 text-xs" disabled={measure.isPending} onClick={() => measure.mutate()}>
            {t("system.leftovers.measure")}
          </Button>
        </p>
      </div>
    </Card>
  );
}

const cores = (n: number) => fixed(n, Number.isInteger(n) ? 0 : 1);
const share = (part: number, whole: number) => (whole > 0 ? Math.min((part / whole) * 100, 100) : 0);
const percent = (part: number, whole: number) => `${share(part, whole)}%`;

const resourceCards: { id: string; icon: LucideIcon; title: MessageKey }[] = [
  { id: "cpu", icon: Cpu, title: "system.resources.cpu" },
  { id: "memory", icon: MemoryStick, title: "system.resources.memory" },
];

function Resources({ live }: { live?: Schemas["LiveView"] }) {
  const { t } = useTranslation();
  const r = live?.resources;
  if (!r) {
    const reason = live?.resources_unavailable;
    return (
      <>
        {resourceCards.map((card) => (
          <Card key={card.id} icon={card.icon}>
            <div className="font-medium">{t(card.title)}</div>
            <p className="text-muted-foreground mt-0.5">
              {!live ? (
                "–"
              ) : reason ? (
                <Trans i18nKey="system.resources.unavailable_reason" values={{ reason }} components={{ reason: <span lang="en" /> }} />
              ) : (
                t("system.resources.unavailable")
              )}
            </p>
          </Card>
        ))}
      </>
    );
  }
  const used = bytes(r.memory_process_bytes);
  const limit = bytes(r.memory_limit_bytes);
  const app = r.memory_process_bytes - r.memory_segment_cache_bytes;
  const budget = r.memory_segment_cache_limit_bytes;
  const segments = bytes(r.memory_segment_cache_bytes);
  const memory = [
    {
      id: "app",
      tone: "bg-primary",
      size: app,
      text: t("system.resources.app", { size: bytes(app) }),
      about: t("system.resources.app_about"),
      hint: t("system.resources.app_hint"),
    },
    {
      id: "segments",
      tone: "bg-primary/45",
      size: r.memory_segment_cache_bytes,
      text: budget
        ? t("system.resources.segments_of", { size: segments, limit: bytes(budget) })
        : t("system.resources.segments_off", { size: segments }),
      about: t("system.resources.segments_about"),
      hint: t("system.resources.segments_hint"),
    },
    {
      id: "kernel",
      tone: "bg-primary/20",
      size: r.memory_kernel_cache_bytes,
      text: t("system.resources.kernel", { size: bytes(r.memory_kernel_cache_bytes) }),
      about: t("system.resources.kernel_about"),
      hint: t("system.resources.kernel_hint"),
    },
  ];
  return (
    <>
      <Card icon={Cpu}>
        <div className="flex items-baseline justify-between gap-3">
          <span className="font-medium">{t("system.resources.cpu")}</span>
          <span className="text-muted-foreground tabular-nums">
            {t("system.resources.cores", {
              used: r.cpu_cores == null ? "–" : fixed(r.cpu_cores, r.cpu_cores < 1 ? 2 : 1),
              limit: cores(r.cpu_limit_cores),
            })}
          </span>
        </div>
        <Meter className="mt-2" label={t("system.resources.cpu_use")} value={share(r.cpu_cores ?? 0, r.cpu_limit_cores)} />
      </Card>
      <Card icon={MemoryStick}>
        <div className="flex items-baseline justify-between gap-3">
          <span className="font-medium">{t("system.resources.memory")}</span>
          <span className="text-muted-foreground tabular-nums">
            {r.memory_limited
              ? t("system.resources.memory_of_limit", { used, limit })
              : t("system.resources.memory_of_host", { used, limit })}
          </span>
        </div>
        <div className="relative mt-2">
          <Meter
            label={t("system.resources.memory_use")}
            parts={memory.map((m) => ({ id: m.id, percent: share(m.size, r.memory_limit_bytes), className: m.tone }))}
          />
          {budget > 0 && (
            <div
              aria-hidden
              className="bg-foreground/60 absolute -top-0.5 h-2.5 w-px forced-colors:bg-[CanvasText]"
              style={{ left: percent(app + budget, r.memory_limit_bytes) }}
            />
          )}
        </div>
        <div className="text-muted-foreground mt-1.5 flex flex-wrap gap-x-4 gap-y-1 text-xs tabular-nums">
          {memory.map((m) => (
            <span key={m.id} className="flex items-center gap-1.5">
              <Swatch className={m.tone} />
              {m.text}
              <InfoTip label={m.about}>{m.hint}</InfoTip>
            </span>
          ))}
        </div>
      </Card>
    </>
  );
}

function DiskCache({ cache: c }: { cache: Schemas["DiskCacheStatus"] }) {
  const { t } = useTranslation();
  const dir = (
    <span className="text-muted-foreground truncate font-mono text-xs" title={c.dir}>
      {c.dir}
    </span>
  );
  if (c.reason) {
    return (
      <Card icon={Database}>
        <div className="flex flex-wrap items-center gap-x-3">
          <Status tone="warning">
            <span className="font-medium">{t("system.disk.not_running")}</span>
          </Status>
          {dir}
        </div>
        <p className="text-muted-foreground mt-0.5">
          <Trans
            i18nKey="system.disk.not_writable"
            values={{ reason: c.reason }}
            components={{
              reason: <span lang="en" />,
              settings: (
                <Link
                  to="/settings/performance"
                  className="text-primary relative underline-offset-4 after:absolute after:-inset-y-1 after:inset-x-0 hover:underline"
                />
              ),
            }}
          />
        </p>
        <PinList cache={c} />
      </Card>
    );
  }
  const h = c.max_age_hours;
  const evictions = h % 24 ? t("system.disk.evictions_unpinned_hours", { count: h }) : t("system.disk.evictions_unpinned_days", { count: h / 24 });
  return (
    <Card icon={Database}>
      <div className="flex items-baseline justify-between gap-3">
        <span className="flex min-w-0 items-baseline gap-3">
          <span className="shrink-0 font-medium">{t("system.disk.title")}</span>
          {dir}
        </span>
        <span className="text-muted-foreground shrink-0 tabular-nums">
          {t("system.disk.used", { used: bytes(c.used_bytes), capacity: bytes(c.capacity_bytes) })}
        </span>
      </div>
      <Meter className="mt-2" label={t("system.disk.use")} value={share(c.used_bytes, c.capacity_bytes)} />
      <div className="text-muted-foreground mt-1.5 space-y-1 text-xs tabular-nums">
        <p>
          {c.free_bytes != null
            ? t("system.disk.segments_free", { count: c.segments, free: bytes(c.free_bytes) })
            : t("system.disk.segments", { count: c.segments })}
        </p>
        <p className="flex items-center gap-1.5">
          {t("system.disk.since_start", { count: c.hits, written: bytes(c.written_bytes), evicted: bytes(c.evicted_bytes) })}
          <InfoTip label={t("system.disk.evictions_about")}>{evictions}</InfoTip>
        </p>
        {c.indexing && (
          <p className="flex items-center gap-1.5">
            <Loader2 className="text-primary size-3.5 animate-spin" />
            {t("system.disk.indexing")}
          </p>
        )}
        {c.capacity_bytes < c.limit_bytes && (
          <p className="text-warning-text">{t("system.disk.lowered", { size: bytes(c.limit_bytes) })}</p>
        )}
        {c.skipped_writes > 0 && (
          <p className="flex items-center gap-1.5">
            {t("system.disk.skipped", { count: c.skipped_writes })}
            <InfoTip label={t("system.disk.skipped_about")}>{t("system.disk.skipped_hint")}</InfoTip>
          </p>
        )}
        {c.failed_writes > 0 && (
          <p className="text-warning-text">
            {t("system.disk.failed", { count: c.failed_writes })}
          </p>
        )}
      </div>
      <PinList cache={c} />
    </Card>
  );
}

type LogRow = Schemas["Entry"] & { id: string };

/** Entries with an ID that later ones do not change, so a row is never built again and text selected in it stays selected. */
function withIds(entries: Schemas["Entry"][]): LogRow[] {
  const seen = new Map<number, number>();
  return entries.map((e) => {
    const n = seen.get(e.time) ?? 0;
    seen.set(e.time, n + 1);
    return { ...e, id: `${e.time}-${n}` };
  });
}

/** Whether some text in `element` is selected, also by a selection that starts above it. */
function hasSelection(element: HTMLElement) {
  const selection = getSelection();
  return !!selection && !selection.isCollapsed && selection.getRangeAt(0).intersectsNode(element);
}

/** Whether someone reads inside `list`: its first child, a marker, is scrolled out of sight, or some of its text is selected. */
function useReading(list: RefObject<HTMLElement | null>) {
  const [scrolled, setScrolled] = useState(false);
  const [selecting, setSelecting] = useState(false);
  useEffect(() => {
    const element = list.current!;
    // Everything further down counts as in sight. A fling can carry the marker from below the window to above it at once,
    // and an observer of the window alone sees no change then.
    const watch = new IntersectionObserver(([entry]) => setScrolled(!entry!.isIntersecting), { rootMargin: "0px 0px 1000000px" });
    watch.observe(element.firstElementChild!);
    const select = () => setSelecting(hasSelection(element));
    document.addEventListener("selectionchange", select);
    return () => {
      watch.disconnect();
      document.removeEventListener("selectionchange", select);
    };
  }, [list]);
  // When the selected row goes away, such as with another level, no event says so.
  useEffect(() => setSelecting(hasSelection(list.current!)));
  return scrolled || selecting;
}

function Logs() {
  const { t } = useTranslation();
  const [paused, setPaused] = useState(false);
  const title = useRef<HTMLHeadingElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const [level, setLevel] = useState<Level>("info");
  const [filter, setFilter] = useState("");
  const [limit, setLimit] = useState(LOG_ROWS);
  const [params, setParams] = useSearchParams();
  const task = params.get("task") ?? undefined;
  const search = useDeferredValue(filter.trim().toLowerCase());
  const logs = useQuery({
    queryKey: ["logs", level, task],
    queryFn: () => body(api.GET("/api/v1/logs", { params: { query: { level, task } } })),
    refetchInterval: 3000,
    placeholderData: keepPreviousData,
    // A level that is opened again while the list holds starts from its current entries, not from those of last time.
    gcTime: 0,
  });
  const entries = useMemo(() => withIds(logs.data ?? []), [logs.data]);
  const matches = (e: LogRow) => !search || `${e.message} ${e.fields} ${e.target}`.toLowerCase().includes(search);
  const reading = useReading(list);
  const hold = (reading || paused) && logs.data !== undefined;
  // The entries from when the reading began. The server sends only the newest ones, so it cannot give them again.
  const [held, setHeld] = useState<{ view: string; entries: LogRow[] }>();
  const view = `${level} ${task ?? ""}`;
  useEffect(() => {
    if (!hold || logs.isPlaceholderData) setHeld(undefined);
    else setHeld((h) => (h?.view === view ? h : { view, entries }));
  }, [hold, view, entries, logs.isPlaceholderData]);
  const still = hold && held?.view === view ? held.entries : undefined;
  const waiting = useMemo(() => {
    if (!still) return [];
    const last = still.at(-1)?.time ?? 0;
    const known = new Set(still.map((e) => e.id));
    return entries.filter((e) => e.time >= last && !known.has(e.id));
  }, [still, entries]).filter(matches).length;
  const shown = (still ?? entries).filter(matches).reverse();
  const rows = shown.slice(0, limit);
  // Timestamps differ in length ("2:11:25 PM", "12:58:47 PM"). The list is monospace, so the longest one in
  // characters sets one width for all, and the level and message columns line up.
  const stampWidth = `${Math.max(0, ...rows.map((e) => stamp(e.time).length))}ch`;

  return (
    <section>
      <div className="mb-3 flex flex-wrap items-center gap-2">
        <h2 ref={title} tabIndex={-1} className="mr-auto scroll-mt-16 font-medium lg:scroll-mt-4">
          {t("system.logs.title")}
        </h2>
        <IconButton
          size="icon"
          variant={paused ? "secondary" : "outline"}
          label={paused ? t("system.logs.follow") : t("system.logs.pause")}
          onClick={() => {
            // Selected text holds the list as well.
            if (paused) getSelection()?.removeAllRanges();
            setPaused(!paused);
          }}
        >
          {paused ? <Play /> : <Pause />}
        </IconButton>
        <Select
          value={task ?? "all"}
          onValueChange={(v) =>
            setParams(
              (p) => {
                if (v === "all") p.delete("task");
                else p.set("task", v);
                return p;
              },
              { replace: true },
            )
          }
        >
          <SelectTrigger aria-label={t("system.logs.task")} className="w-full sm:w-52">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="all">{t("system.logs.all")}</SelectItem>
            {Object.entries(jobTitles).map(([job, title]) => (
              <SelectItem key={job} value={job}>
                {t(title)}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <div className="relative w-full sm:w-56">
          <Search className="text-muted-foreground pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2" aria-hidden />
          <Input
            type="search"
            className="pl-8"
            placeholder={t("system.logs.filter")}
            aria-label={t("system.logs.filter_label")}
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
          />
        </div>
        <ToggleGroup
          type="single"
          variant="outline"
          className="max-w-full flex-wrap"
          aria-label={t("system.logs.level_label")}
          value={level}
          onValueChange={(value) => value && setLevel(value as Level)}
        >
          {levels.map((l) => (
            <ToggleGroupItem key={l.level} value={l.level} className="data-[state=on]:bg-primary/15 data-[state=on]:text-primary px-3">
              {t(l.label)}
            </ToggleGroupItem>
          ))}
        </ToggleGroup>
      </div>
      <NotRefreshed query={logs} className="mb-3" />
      {/* The bar also shows when no held entry matches the filter, because one that came later may. */}
      <div ref={list}>
        {/* The marker of `useReading`. Below `lg` it sits as much higher as the top bar covers. */}
        <div aria-hidden className="pointer-events-none relative -top-12 h-px lg:top-0" />
        {/* It takes no height, so nothing moves when it shows, and it sits where rows are mostly empty. */}
        <div className="sticky top-14 z-10 flex h-0 items-start justify-end px-2 lg:top-2">
          {/* The number of new entries grows all the time, so only that the list holds is announced. */}
          <span role="status" className="sr-only">
            {hold && t("system.logs.held")}
          </span>
          {hold && (
            <div className="bg-popover text-popover-foreground flex min-h-8 max-w-full flex-wrap items-center gap-x-2.5 gap-y-1 rounded-lg border py-0.5 pr-1 pl-3 text-xs shadow-md">
              <Pause className="text-muted-foreground size-3.5" aria-hidden />
              <span className="tabular-nums">{waiting > 0 ? t("system.logs.new", { count: waiting }) : t("system.logs.held")}</span>
              <Button
                size="xs"
                variant="outline"
                onClick={() => {
                  setPaused(false);
                  getSelection()?.removeAllRanges();
                  title.current?.scrollIntoView({ block: "start" });
                  title.current?.focus({ preventScroll: true });
                }}
              >
                <ArrowUp />
                {t("system.logs.latest")}
              </Button>
            </div>
          )}
        </div>
        {logs.isPending ? (
          <Loading />
        ) : !logs.data ? (
          <Failure error={logs.error} />
        ) : shown.length === 0 ? (
          <Empty title={t("system.logs.empty_title")}>{search ? t("system.logs.no_match") : t("system.logs.empty")}</Empty>
        ) : (
          <>
            <ul className="bg-card divide-y rounded-lg border font-mono text-xs">
              {rows.map((e, i) => (
                <Fragment key={e.id}>
                  <li className="hover:bg-muted/40 flex flex-wrap gap-x-3 px-3 py-1.5 sm:flex-nowrap">
                    <time
                      className="text-muted-foreground shrink-0 tabular-nums sm:min-w-(--stamp)"
                      style={{ "--stamp": stampWidth } as CSSProperties}
                      title={stamp(e.time)}
                    >
                      <span className="sm:hidden">{clock(e.time)}</span>
                      <span className="hidden sm:inline">{stamp(e.time)}</span>
                    </time>
                    <span className={cn("w-10 shrink-0 uppercase", tone[e.level])}>{e.level}</span>
                    <div className="min-w-0 flex-1 basis-full break-words sm:basis-auto">
                      <span lang="en">{e.message}</span>
                      {e.task && !task && (
                        <Badge variant="outline" className="ml-1.5 max-w-full align-middle font-sans">
                          {Object.hasOwn(jobTitles, e.task) ? t(jobTitles[e.task as keyof typeof jobTitles]) : e.task}
                        </Badge>
                      )}
                      {e.fields && (
                        <span lang="en" className="text-muted-foreground">
                          {" "}
                          {e.fields}
                        </span>
                      )}
                      <span className="text-muted-foreground"> · {e.target}</span>
                    </div>
                  </li>
                  {i + 1 < Math.min(limit, shown.length) && shown[i + 1]?.run !== e.run && (
                    <li className="bg-muted/40 text-muted-foreground flex items-center gap-2 px-3 py-1.5 font-sans">
                      <span data-slot="status-dot" className="bg-primary size-1.5 rounded-full" />
                      <span className="text-foreground font-medium">{t("system.logs.restarted")}</span>
                      {e.run && <time className="tabular-nums">{stamp(e.run)}</time>}
                    </li>
                  )}
                </Fragment>
              ))}
            </ul>
            {shown.length > LOG_ROWS && (
              <div className="text-muted-foreground mt-3 flex items-center justify-end gap-2 text-xs">
                <span className="tabular-nums">
                  {t("system.logs.shown", { shown: Math.min(limit, shown.length), total: shown.length })}
                </span>
                {limit > LOG_ROWS && (
                  <Button variant="ghost" size="sm" onClick={() => setLimit(LOG_ROWS)}>
                    {t("system.logs.fewer")}
                  </Button>
                )}
                {limit < shown.length && (
                  <Button variant="outline" size="sm" onClick={() => setLimit((n) => n + LOG_ROWS)}>
                    {t("system.logs.more")}
                  </Button>
                )}
              </div>
            )}
          </>
        )}
      </div>
    </section>
  );
}
