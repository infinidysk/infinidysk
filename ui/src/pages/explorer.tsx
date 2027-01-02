import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  ArrowDownNarrowWide,
  ArrowUpNarrowWide,
  ChevronDown,
  ChevronRight,
  Cloud,
  Copy,
  Download,
  File,
  FileArchive,
  Folder,
  Info,
  Link2,
  Loader2,
  Play,
  RefreshCw,
  ScanSearch,
  Search,
  SlidersHorizontal,
  Stethoscope,
  Trash2,
  TriangleAlert,
  Wrench,
  X,
} from "lucide-react";
import { type CSSProperties, type ReactNode, useEffect, useRef, useState } from "react";
import type { TFunction } from "i18next";
import { Trans, useTranslation } from "react-i18next";
import { Link, useSearchParams } from "react-router";
import { toast } from "sonner";
import { api, body, HttpError, type Schemas } from "../api/client";
import type { operations } from "../api/schema";
import { canReconnect, fileStates, fileTones, type Service, serves, serviceNames, usesTorrents } from "../debrid";
import { useDebridOnly } from "../debrid-accounts";
import { ago, bytes, duration, fixed, millis, num, rate, stamp, typedCount, typedNumber } from "../format";
import type { MessageKey } from "../i18n";
import { TO_TITLE, useSettings } from "../settings";
import { cn } from "@/lib/utils";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { ToggleGroup, ToggleGroupItem } from "@/components/ui/toggle-group";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Sheet, SheetContent, SheetDescription, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import {
  checkRepairs,
  CheckStatus,
  ConfirmButton,
  Empty,
  Fact,
  Failure,
  healthStates,
  healthTones,
  IconButton,
  InfoTip,
  inlineLink,
  Loading,
  NotRefreshed,
  PAGE,
  PageHeader,
  Pager,
  Panel,
  ReleaseName,
  RowActions,
  Status,
  useReadFailed,
} from "../ui";
import { copyStreamLink, download, playable, Player } from "./player";
import { FilePin, PinBadge } from "../pins";
import { Reconnect } from "./debrid";
import { HostedFileHealth } from "./hosted-health";
import { KeptFile } from "./kept-files";
import { Par2Actions } from "../par2";

type Entry = Schemas["FileEntry"];
type Filters = NonNullable<operations["get_files"]["parameters"]["query"]>;

/** Tree page size: one Load more adds this many children. */
const LIMIT = 100;
/** Select values cannot be empty; this stands in for "no filter". */
const ANY = "any";
const DAY = 24 * 60 * 60 * 1000;
const WITHIN: Record<string, number> = { "24h": DAY, "7d": 7 * DAY, "30d": 30 * DAY };

async function files(query: Filters) {
  return body(api.GET("/api/v1/files", { params: { query } }));
}

/** Whether a debrid service holds the file. It has no articles, NZB or PAR2 data, and its health is another one. */
const isTorrent = (entry: Entry) => entry.source === "torrent";
/** Whether the account of a torrent file serves nothing, so neither Play nor Download can work. */
const isDown = (entry: Entry) => !!entry.hosted && !serves(entry.hosted.account_state);

function HealthStatus({ entry, compact }: { entry: Entry; compact?: boolean }) {
  const { t } = useTranslation();
  if (entry.hosted)
    return (
      <Status tone={fileTones[entry.hosted.state]} compact={compact} dot={compact}>
        {t(fileStates[entry.hosted.state])}
      </Status>
    );
  if (entry.item_id == null || entry.kind === "directory" || !entry.state) return null;
  // The table's Health column is a dot wide on phones; the label stays for screen readers.
  return (
    <Status tone={healthTones[entry.state]} compact={compact} dot={compact}>
      {t(healthStates[entry.state])}
    </Status>
  );
}

function Icon({ entry }: { entry: Entry }) {
  const className = "text-muted-foreground size-4 shrink-0";
  if (entry.kind === "directory") return <Folder className={className} />;
  if (entry.kind === "symlink") return <Link2 className={className} />;
  if (entry.storage === "multipart") return <FileArchive className={className} />;
  if (isTorrent(entry)) return <Cloud className={className} />;
  return <File className={className} />;
}

type Actions = {
  play: (entry: Entry) => void;
  select: (entry: Entry) => void;
  check: (id: string) => void;
  remove: (entry: Entry) => void;
};

function EntryActions({ entry, actions }: { entry: Entry; actions: Actions }) {
  const { t } = useTranslation();
  const file = entry.kind === "file";
  const id = entry.item_id;
  return (
    <RowActions
      name={entry.name}
      actions={[
        file && playable(entry.name) && { label: t("explorer.action.play"), icon: <Play />, disabled: isDown(entry), onSelect: () => actions.play(entry) },
        !!id && entry.path !== "/content" && { label: t("explorer.action.details"), icon: <Info />, onSelect: () => actions.select(entry) },
        file && { label: t("explorer.action.download"), icon: <Download />, disabled: isDown(entry), onSelect: () => void download(entry.path, entry.name) },
        !!id && file && !isTorrent(entry) && { label: t("explorer.action.recheck_health"), icon: <Stethoscope />, onSelect: () => actions.check(id) },
        // Only library items; the same items under `/.ids` and the symlink folders are views of them.
        !!id &&
          entry.path.startsWith("/content/") && {
            label: t("explorer.action.remove"),
            icon: <Trash2 />,
            destructive: true,
            onSelect: () => actions.remove(entry),
          },
      ]}
    />
  );
}

/** Breakpoints of the columns phones and tablets hide. Head, rows and message rows share them, so the column count always matches. */
const column = {
  nextCheck: "hidden lg:table-cell",
  added: "hidden md:table-cell",
  size: "hidden sm:table-cell",
};

function Cells({ entry, actions, name }: { entry: Entry; actions: Actions; name: ReactNode }) {
  return (
    <>
      <TableCell className="w-full max-w-0">{name}</TableCell>
      <TableCell>
        {entry.kind === "directory" || (!entry.state && !entry.hosted) ? (
          <span className="text-muted-foreground hidden sm:inline">–</span>
        ) : (
          <HealthStatus entry={entry} compact />
        )}
      </TableCell>
      <TableCell className={cn("text-muted-foreground", column.nextCheck)} title={entry.next_check ? stamp(entry.next_check) : undefined}>
        {entry.next_check ? ago(entry.next_check) : ""}
      </TableCell>
      <TableCell className={cn("text-muted-foreground", column.added)} title={entry.added ? stamp(entry.added) : undefined}>
        {entry.added ? ago(entry.added) : ""}
      </TableCell>
      <TableCell className={cn("text-right tabular-nums", column.size)}>
        {entry.size != null ? bytes(entry.size) : <span className="text-muted-foreground">–</span>}
      </TableCell>
      <TableCell>
        <EntryActions entry={entry} actions={actions} />
      </TableCell>
    </>
  );
}

function Name({ entry, detail }: { entry: Entry; detail?: ReactNode }) {
  return (
    <span className="flex min-w-0 items-center gap-2">
      <Icon entry={entry} />
      <span className="min-w-0">
        <span className="block truncate" title={entry.name}>
          <ReleaseName name={entry.name} />
        </span>
        {entry.pin_state && <PinBadge state={entry.pin_state} />}
        {detail}
      </span>
    </span>
  );
}

// Tree indents scale with `--depth`, tighter on phones so names keep their room.
const indent = "pl-[calc(var(--depth)*0.75rem)] sm:pl-[calc(var(--depth)*1.25rem)]";
const inset = "pl-[calc(var(--depth)*0.75rem+1.75rem)] sm:pl-[calc(var(--depth)*1.25rem+1.75rem)]";

/**
 * A row with one message under Name and Health, in the tree or the list. A single cell spanning all six columns would
 * bring back the columns phones hide (a `table-fixed` table counts them) and squeeze the names, so the other cells keep
 * their breakpoints.
 */
function MessageRow({
  depth,
  className,
  rowClassName,
  children,
}: {
  depth: number;
  className?: string;
  rowClassName?: string;
  children: ReactNode;
}) {
  return (
    <TableRow className={rowClassName}>
      <TableCell colSpan={2} style={{ "--depth": depth } as CSSProperties} className={cn("whitespace-normal", className)}>
        {children}
      </TableCell>
      <TableCell className={column.nextCheck} />
      <TableCell className={column.added} />
      <TableCell className={column.size} />
      <TableCell />
    </TableRow>
  );
}

// An open folder's toggle carries `aria-expanded`, which the row's open-menu tint also matches. Keep that tint for
// hover, selection and an open row menu only, so open folders do not look hovered.
const treeRow =
  "[&:has([data-tree-toggle][aria-expanded=true]):not(:hover):not([data-state=selected]):not(:has([aria-haspopup][aria-expanded=true]))]:bg-transparent";

/** One directory's children in tree mode, each expandable in place. */
function TreeRows({
  path,
  depth,
  sort,
  actions,
  selected,
  system = true,
}: {
  path: string;
  depth: number;
  sort: Pick<Filters, "sort" | "order">;
  actions: Actions;
  selected?: string;
  /** At the root, false shows only `/content`. */
  system?: boolean;
}) {
  const { t } = useTranslation();
  const [limit, setLimit] = useState(LIMIT);
  const [open, setOpen] = useState<Set<string>>(() => new Set(depth === 0 ? ["/content"] : []));
  const page = useQuery({
    queryKey: ["files", { path, ...sort, limit }],
    queryFn: () => files({ path, ...sort, limit }),
    placeholderData: keepPreviousData,
    refetchInterval: (q) => q.state.data?.entries.some((e) => e.pin_state === "pinning" || e.pin_state === "queued") ? 5000 : 30000,
  });
  const depthVar = { "--depth": depth } as CSSProperties;
  const failed = useReadFailed(page);
  if (!page.data)
    return page.error ? (
      <MessageRow depth={depth} className={cn(inset, "text-destructive break-words")}>
        <span lang="en">{page.error.message}</span>
      </MessageRow>
    ) : (
      <MessageRow depth={depth} className={cn(inset, "text-muted-foreground")}>
        {t("explorer.loading")}
      </MessageRow>
    );
  const toggle = (p: string) =>
    setOpen((o) => {
      const next = new Set(o);
      if (!next.delete(p)) next.add(p);
      return next;
    });
  const entries = system ? page.data.entries : page.data.entries.filter((e) => e.path === "/content");
  return (
    <>
      {/* A failed poll keeps the cached rows mounted, so expanded folders stay open. */}
      {failed && (
        <MessageRow depth={depth} className={inset}>
          <NotRefreshed query={page} />
        </MessageRow>
      )}
      {entries.map((entry) => {
        const dir = entry.kind === "directory";
        const expanded = open.has(entry.path);
        return [
          <TableRow
            key={entry.path}
            className={dir ? treeRow : undefined}
            data-state={selected && entry.item_id === selected ? "selected" : undefined}
          >
            <Cells
              entry={entry}
              actions={actions}
              name={
                <button
                  type="button"
                  data-tree-toggle={dir || undefined}
                  aria-expanded={dir ? expanded : undefined}
                  style={depthVar}
                  className={cn(indent, "flex w-full min-w-0 items-center gap-1 text-left")}
                  onClick={() => (dir ? toggle(entry.path) : entry.item_id && actions.select(entry))}
                >
                  {dir ? (
                    expanded ? (
                      <ChevronDown className="size-4 shrink-0" />
                    ) : (
                      <ChevronRight className="size-4 shrink-0" />
                    )
                  ) : (
                    <span className="w-4 shrink-0" />
                  )}
                  <Name entry={entry} />
                </button>
              }
            />
          </TableRow>,
          dir && expanded && (
            <TreeRows
              key={`${entry.path}/`}
              path={entry.path}
              depth={depth + 1}
              sort={sort}
              actions={actions}
              selected={selected}
            />
          ),
        ];
      })}
      {page.data.total > page.data.entries.length && (
        <MessageRow depth={depth} className={inset}>
          <Button variant="ghost" size="xs" onClick={() => setLimit((l) => l + LIMIT)} disabled={page.isFetching}>
            {t("explorer.tree.load_more", {
              shown: Math.min(LIMIT, page.data.total - page.data.entries.length),
              count: page.data.total - page.data.entries.length,
            })}
          </Button>
        </MessageRow>
      )}
      {page.data.total === 0 && (
        <MessageRow depth={depth} className={cn(inset, "text-muted-foreground")}>
          {t("explorer.tree.empty")}
        </MessageRow>
      )}
    </>
  );
}

const outcomes: Record<Schemas["AnalysisOutcome"], MessageKey> = {
  discovered: "explorer.media.outcome.discovered",
  no_streams: "explorer.media.outcome.no_streams",
  unsupported: "explorer.media.outcome.unsupported",
  inconclusive: "explorer.media.outcome.inconclusive",
};

/** Stream kinds as ffprobe names them. */
type StreamKind = "video" | "audio" | "subtitle" | "data" | "attachment";

const streamKinds: Record<StreamKind, MessageKey> = {
  video: "explorer.media.kind.video",
  audio: "explorer.media.kind.audio",
  subtitle: "explorer.media.kind.subtitle",
  data: "explorer.media.kind.data",
  attachment: "explorer.media.kind.attachment",
};

/** The name of a stream kind; one the UI does not know shows as ffprobe names it. */
function kindName(t: TFunction, kind: string): string {
  return Object.hasOwn(streamKinds, kind) ? t(streamKinds[kind as StreamKind]) : kind;
}

/** One stream as a compact line: "Video · hevc Main 10 · 3840×2160 · 23.976 fps · HDR (PQ)". */
function streamLine(t: TFunction, s: Schemas["MediaStream"]): string {
  const parts = [
    kindName(t, s.kind),
    [s.codec, s.profile].filter(Boolean).join(" "),
    s.width && s.height ? `${s.width}×${s.height}` : null,
    s.frame_rate ? `${fixed(s.frame_rate, 3, true)} fps` : null,
    s.hdr ? `HDR (${s.hdr.toUpperCase()})` : null,
    s.channel_layout ?? (s.channels ? t("explorer.media.channels", { count: s.channels }) : null),
    s.sample_rate ? `${fixed(s.sample_rate / 1000, 3, true)} kHz` : null,
    s.bps ? rate(s.bps) : null,
    s.language,
    s.title,
    s.default ? t("explorer.media.default") : null,
    s.forced ? t("explorer.media.forced") : null,
  ];
  return parts.filter(Boolean).join(" · ");
}

/** All subtitle streams as one line: "3 subtitles · subrip · eng, spa (Latin American), fre forced". */
function subtitleLine(t: TFunction, subs: Schemas["MediaStream"][]): string {
  const codecs = [...new Set(subs.map((s) => s.codec))].join(", ");
  const tracks = subs.map((s) =>
    [s.language ?? "und", s.title && `(${s.title})`, s.forced && t("explorer.media.forced")].filter(Boolean).join(" "),
  );
  return [t("explorer.media.subtitles", { count: subs.length }), codecs, tracks.join(", ")].join(" · ");
}

/** An analysis outcome with the reason ffprobe gave, which stays English: "Analysis failed: <reason>". */
function OutcomeReason({ outcome, reason }: { outcome: Exclude<Schemas["AnalysisOutcome"], "discovered">; reason: string }) {
  const components = { reason: <span lang="en" /> };
  switch (outcome) {
    case "no_streams":
      return <Trans i18nKey="explorer.media.outcome_reason.no_streams" values={{ reason }} components={components} />;
    case "unsupported":
      return <Trans i18nKey="explorer.media.outcome_reason.unsupported" values={{ reason }} components={components} />;
    case "inconclusive":
      return <Trans i18nKey="explorer.media.outcome_reason.inconclusive" values={{ reason }} components={components} />;
  }
}

function Media({ media }: { media: Schemas["MediaView"] }) {
  const { t } = useTranslation();
  const { info, defect } = media;
  const subs = info?.streams.filter((s) => s.kind === "subtitle") ?? [];
  return (
    <div>
      <h3 className="text-muted-foreground mb-1.5 flex items-center gap-1.5 text-xs font-medium tracking-wide uppercase">
        {t("explorer.media.title")}
        <InfoTip label={t("explorer.media.about")}>{t("explorer.media.hint")}</InfoTip>
      </h3>
      {defect && (
        <p className="text-destructive mb-1.5">
          {t("explorer.media.defect", { offset: defect.offset_bytes, size: bytes(defect.claimed_bytes) })}
        </p>
      )}
      {info ? (
        <>
          <p>
            {info.container}
            {info.duration_ms != null && ` · ${duration(Math.round(info.duration_ms / 1000))}`}
            {info.bps != null && ` · ${rate(info.bps)}`}
          </p>
          <ul className="mt-1 space-y-0.5">
            {info.streams
              .filter((s) => s.kind !== "subtitle")
              .map((s, i) => (
                <li key={i} className="text-muted-foreground text-xs">
                  {streamLine(t, s)}
                </li>
              ))}
            {subs.length > 0 && <li className="text-muted-foreground text-xs">{subtitleLine(t, subs)}</li>}
          </ul>
        </>
      ) : (
        !media.pending &&
        !media.outcome && (
          <p className="text-muted-foreground">
            {media.available ? t("explorer.media.not_analyzed") : t("explorer.media.no_ffprobe")}
          </p>
        )
      )}
      {media.pending ? (
        <p className="text-muted-foreground mt-1 text-xs">{t("explorer.media.queued")}</p>
      ) : (
        media.outcome &&
        media.outcome !== "discovered" && (
          <p className="text-muted-foreground mt-1 text-xs" title={media.attempted_at ? stamp(media.attempted_at) : undefined}>
            {media.reason ? <OutcomeReason outcome={media.outcome} reason={media.reason} /> : t(outcomes[media.outcome])}
            {media.attempted_at && <> {t("explorer.media.attempted", { time: ago(media.attempted_at) })}</>}
          </p>
        )
      )}
    </div>
  );
}

function ReadHistory({ id }: { id: string }) {
  const { t } = useTranslation();
  const reads = useQuery({
    queryKey: ["file-reads", id],
    queryFn: () => body(api.GET("/api/v1/files/{id}/reads", { params: { path: { id } } })),
  });
  const list = reads.data ?? [];
  const served = list.reduce((n, r) => n + r.served, 0);
  const stalls = list.reduce((n, r) => n + r.stalls, 0);
  const waits = list.flatMap((r) => (r.first_byte_ms == null ? [] : [r.first_byte_ms])).sort((a, b) => a - b);
  return (
    <div>
      <h3 className="text-muted-foreground mb-1.5 text-xs font-medium tracking-wide uppercase">{t("explorer.reads.title")}</h3>
      <NotRefreshed query={reads} className="mb-1" />
      {reads.isPending ? (
        <p className="text-muted-foreground">{t("explorer.loading")}</p>
      ) : !reads.data ? (
        <p lang="en" className="text-destructive">
          {reads.error.message}
        </p>
      ) : list.length === 0 ? (
        <p className="text-muted-foreground">{t("explorer.reads.none")}</p>
      ) : (
        <>
          <p>
            {t("explorer.reads.opens", { count: list.length })} · {t("explorer.reads.served", { size: bytes(served) })}
            {waits.length > 0 &&
              ` · ${t("explorer.reads.first_byte", { time: millis(waits[Math.floor(waits.length / 2)]!) })}`}
            {stalls > 0 && <span className="text-warning-text"> · {t("explorer.reads.stalls", { count: stalls })}</span>}
          </p>
          <ul className="mt-1 space-y-0.5">
            {list.slice(0, 8).map((r) => (
              <li key={`${r.opened_at}-${r.closed_at}`} className="text-muted-foreground flex items-baseline gap-3 text-xs">
                <span className="w-28 shrink-0" title={stamp(r.closed_at)}>
                  {ago(r.closed_at)}
                </span>
                <span className="min-w-0 truncate" title={r.client}>
                  {r.delivery === "fuse" ? "FUSE" : "WebDAV"} · {bytes(r.served)}
                  {r.first_byte_ms != null && ` · ${millis(r.first_byte_ms)}`}
                  {r.stalls > 0 && ` · ${t("explorer.reads.stalls", { count: r.stalls })}`}
                  {r.end_reason === "eof" && ` · ${t("explorer.reads.to_end")}`}
                </span>
              </li>
            ))}
          </ul>
        </>
      )}
    </div>
  );
}

function removalPreview(id: string) {
  return body(api.GET("/api/v1/files/{id}/removal", { params: { path: { id } } }));
}

/**
 * Confirms removing one library item, with a preview of what goes. For a file in a folder below a category, it
 * offers removing that whole folder instead.
 */
function RemoveDialog({
  id,
  service,
  open,
  onOpenChange,
  onRemoved,
}: {
  id: string;
  /** Where the item is from, for a torrent file. */
  service?: Service;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** Gets the removed item IDs (the dialog's item and the removed target, which is its folder for a whole-folder
   * removal) and the removed path. */
  onRemoved: (ids: string[], path: string) => void;
}) {
  const { t } = useTranslation();
  const [forget, setForget] = useState(false);
  const [scope, setScope] = useState<"file" | "folder">("file");
  const [typed, setTyped] = useState("");
  const item = useQuery({ queryKey: ["removal", id], queryFn: () => removalPreview(id), enabled: open });
  const folderId = item.data?.folder ?? undefined;
  const folder = useQuery({
    queryKey: ["removal", folderId],
    queryFn: () => removalPreview(folderId!),
    enabled: open && !!folderId && scope === "folder",
  });
  const whole = !!folderId && scope === "folder";
  const preview = whole ? folder : item;
  const target = whole ? folderId : id;
  // Each time the dialog is open is one session, and closing it ends the session. A removal remembers the session it
  // started in. When it finishes, it always reports the removed path, but it only closes the dialog if its session is
  // still the current one. A request that outlives its dialog (closed, or closed and opened again for the same or
  // another item) cannot close or reset a newer one. Unmounting ends the session too.
  const session = useRef(0);
  useEffect(
    () => () => {
      session.current += 1;
    },
    [],
  );
  const client = useQueryClient();
  // Event handlers can run before React renders the pending mutation state.
  const pendingSession = useRef<number | null>(null);
  const remove = useMutation({
    // `files` is the count the user confirmed; the server refuses with 409 if the item holds a different number now.
    mutationFn: async (v: { id: string; path: string; files: number; forget: boolean; session: number }) => {
      await body(
        api.DELETE("/api/v1/files/{id}", {
          params: { path: { id: v.id }, query: { forget_history: v.forget, files: v.files } },
        }),
      );
      return v;
    },
    onSuccess: ({ id: target, path, session: started }) => {
      toast.success(t("explorer.remove.done"));
      if (started === session.current) close();
      onRemoved([id, target], path);
    },
    onError: (error, { path, session: started }) => {
      // The dialog that would show this failure is gone, so report it here.
      if (started !== session.current) {
        toast.error(
          <Trans i18nKey="explorer.remove.failed" values={{ path, error: error.message }} components={{ error: <span lang="en" /> }} />,
        );
        return;
      }
      // What the item holds changed since the preview: count again and ask for the new count.
      if (error instanceof HttpError && error.status === 409) {
        setTyped("");
        void client.invalidateQueries({ queryKey: ["removal"] });
      }
    },
    onSettled: (_result, _error, request) => {
      if (pendingSession.current === request.session) pendingSession.current = null;
    },
  });
  function close() {
    session.current += 1;
    onOpenChange(false);
    remove.reset();
    setScope("file");
    setForget(false);
    setTyped("");
  }
  const p = preview.data;
  // Removing several files at once is a bulk delete, so it asks for the file count to be typed first. This covers a
  // folder opened directly as well as the whole-folder choice for a file.
  const bulk = !!p && p.files > 1;
  const deletable = !!p && !p.kept && !preview.isError && !preview.isFetching && (!bulk || typedCount(typed, p.files));
  return (
    <Dialog open={open} onOpenChange={(next) => (next ? onOpenChange(true) : close())}>
      <DialogContent>
        <DialogHeader>
          <DialogTitle>{t("explorer.remove.title")}</DialogTitle>
          {folderId && (
            <ToggleGroup
              type="single"
              variant="outline"
              aria-label={t("explorer.remove.scope")}
              className="w-full"
              value={scope}
              onValueChange={(v) => {
                if (!v || pendingSession.current === session.current) return;
                setScope(v as "file" | "folder");
                setTyped("");
                remove.reset();
              }}
            >
              <ToggleGroupItem value="file" className="data-[state=on]:bg-primary/15 data-[state=on]:text-primary flex-1">
                {t("explorer.remove.only_file")}
              </ToggleGroupItem>
              <ToggleGroupItem value="folder" className="data-[state=on]:bg-primary/15 data-[state=on]:text-primary flex-1">
                {t("explorer.remove.whole_folder")}
              </ToggleGroupItem>
            </ToggleGroup>
          )}
          <DialogDescription>
            {preview.isPending
              ? t("explorer.remove.counting")
              : preview.isError
                ? t("explorer.remove.count_failed")
                : p!.kept === "configured"
                  ? (
                      <Trans
                        i18nKey="explorer.remove.kept_category"
                        components={{
                          settings_link: (
                            <Link
                              to="/settings/download-client"
                              className="text-foreground relative underline underline-offset-4 after:absolute after:-inset-y-1 after:inset-x-0"
                            />
                          ),
                        }}
                      />
                    )
                  : p!.kept === "not_empty"
                    ? t("explorer.remove.kept_not_empty")
                    : p!.kept === "root"
                      ? t("explorer.remove.kept_root")
                      : p!.files === 0
                        ? t("explorer.remove.no_files")
                        : [
                            p!.directories > 1
                              ? t("explorer.remove.summary_files_in_folders", {
                                  count: p!.files,
                                  in_folders: t("explorer.remove.summary_in_folders", { count: p!.directories }),
                                  size: bytes(p!.bytes),
                                })
                              : t("explorer.remove.summary", { count: p!.files, size: bytes(p!.bytes) }),
                            p!.links.length > 0 && t("explorer.remove.links_break"),
                            service && t("explorer.remove.stays_at_service", { service: serviceNames[service] }),
                          ]
                            .filter(Boolean)
                            .join(" ")}
          </DialogDescription>
        </DialogHeader>
        {preview.isError && <Failure error={preview.error} />}
        {p && !p.kept && (
          <div className="min-w-0 space-y-3">
            <p className="text-muted-foreground font-mono text-xs break-all">{p.path}</p>
            {p.job && (
              <div className="flex items-center gap-2">
                <Switch id="forget" checked={forget} onCheckedChange={setForget} />
                <Label htmlFor="forget">{t("explorer.remove.forget")}</Label>
              </div>
            )}
            {bulk && (
              <div className="space-y-1.5">
                <Label htmlFor="remove-count">
                  {/* Plain digits, as the text to type. The count with digit grouping is accepted too. */}
                  <Trans
                    i18nKey="common.type_to_confirm"
                    values={{ expected: String(p.files) }}
                    components={{ code: <span className="font-mono" /> }}
                  />
                </Label>
                <Input id="remove-count" value={typed} autoComplete="off" onChange={(e) => setTyped(e.target.value)} />
              </div>
            )}
          </div>
        )}
        {remove.isError && <Failure error={remove.error} />}
        <DialogFooter>
          <Button variant="outline" onClick={close}>
            {t("common.cancel")}
          </Button>
          <Button variant="destructive" disabled={!deletable || remove.isPending}
            onClick={() => {
              const started = session.current;
              if (!deletable || pendingSession.current === started) return;
              pendingSession.current = started;
              remove.mutate({ id: target, path: p.path, files: p.files, forget, session: started });
            }}
          >
            {remove.isPending && <Loader2 className="animate-spin" />}
            {folderId
              ? whole
                ? t("explorer.remove.confirm_folder")
                : t("explorer.remove.confirm_file")
              : t("explorer.remove.confirm")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

/** Why a torrent file cannot be played now, when its account is the reason, and the way back. */
function HostedAccess({ hosted }: { hosted: Schemas["HostedFile"] }) {
  const { t } = useTranslation();
  const { account_state: state, account_name: name } = hosted;
  const service = serviceNames[hosted.service];
  if (serves(state)) return null;
  return (
    <Alert>
      <TriangleAlert className="text-warning-text" />
      <AlertDescription>
        <p>
          {state === "removed"
            ? t("explorer.hosted.down_removed", { service })
            : state === "disabled"
              ? t("explorer.hosted.down_disabled", { name })
              : state === "unauthorized"
                ? t("explorer.hosted.down_token", { service })
                : state === "plan"
                  ? t("explorer.hosted.down_plan", { service })
                  : t("explorer.hosted.down_checking", { service })}
        </p>
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
          {canReconnect(state) && <Reconnect id={hosted.account} />}
          <Button variant="outline" size="xs" className="mt-1 no-underline! max-sm:h-9" asChild>
            <Link to="/settings/debrid" state={TO_TITLE}>
              {t("torrent_clients.account_link")}
            </Link>
          </Button>
        </div>
      </AlertDescription>
    </Alert>
  );
}

/** The state of the import job behind a file. */
const jobStates: Record<Schemas["JobState"], MessageKey> = {
  completed: "explorer.details.job_completed",
  failed: "explorer.details.job_failed",
};

function Details({
  id,
  actions,
  onClose,
  onRemove,
}: {
  id: string;
  actions: Actions;
  onClose: () => void;
  /**
   * Opens the removal dialog. Explorer owns it, so a removal that closes these details cannot take a newer
   * confirmation with them.
   */
  onRemove: (entry: Entry) => void;
}) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const details = useQuery({
    queryKey: ["file", id],
    queryFn: () => body(api.GET("/api/v1/files/{id}", { params: { path: { id } } })),
    refetchInterval: (q) => (q.state.data?.media?.pending ? 2000 : false),
  });
  const analyze = useMutation({
    mutationFn: () => body(api.POST("/api/v1/files/{id}/analyze", { params: { path: { id } } })),
    onSuccess: () => {
      toast.success(t("explorer.details.analysis_queued"));
      void client.invalidateQueries({ queryKey: ["file", id] });
    },
    onError: (e) => toast.error(e.message),
  });
  const repair = useMutation({
    mutationFn: () => body(api.POST("/api/v1/files/{id}/repair", { params: { path: { id } } })),
    onSuccess: () => {
      toast.success(t("explorer.details.repair_started"));
      void client.invalidateQueries({ queryKey: ["files"] });
      void client.invalidateQueries({ queryKey: ["file", id] });
    },
    onError: (e) => toast.error(e.message),
  });
  // The item is gone, for example removed with its folder while these details were still loading.
  const gone = details.error instanceof HttpError && details.error.status === 404;
  useEffect(() => {
    if (gone) onClose();
  }, [gone, onClose]);
  const entry = details.data?.entry;

  // A sheet from the right (DESIGN.md › Modality: detail views), so the list keeps its place.
  return (
    <Sheet open onOpenChange={(open) => !open && onClose()}>
      <SheetContent className="gap-0 data-[side=right]:w-full data-[side=right]:sm:max-w-xl">
        <SheetHeader className="border-b pr-12">
          <SheetTitle className="wrap-anywhere">{entry ? <ReleaseName name={entry.name} /> : t("explorer.details.title")}</SheetTitle>
          <SheetDescription className="font-mono text-xs break-all">{entry?.path ?? "\u00a0"}</SheetDescription>
        </SheetHeader>
        <div className="min-h-0 flex-1 overflow-y-auto p-4">
          {details.isPending ? (
            <Loading />
          ) : !details.data ? (
            <Failure error={details.error} />
          ) : (
            (() => {
              const { entry, checks, job, links, segments, contents, has_nzb, media } = details.data;
              const file = entry.kind === "file";
              const usenet = file && !isTorrent(entry);
              return (
                <div className="space-y-6">
                  <NotRefreshed query={details} modal />
                  <div className="flex flex-wrap gap-2">
                    {file && playable(entry.name) && (
                      // The player is a dialog of its own; close these details first so modals never stack.
                      <Button
                        size="sm"
                        disabled={isDown(entry)}
                        onClick={() => {
                          onClose();
                          actions.play(entry);
                        }}
                      >
                        <Play />
                        {t("explorer.action.play")}
                      </Button>
                    )}
                    {file && (
                      <Button variant="outline" size="sm" disabled={isDown(entry)} onClick={() => void download(entry.path, entry.name)}>
                        <Download />
                        {t("explorer.action.download")}
                      </Button>
                    )}
                    {file && (
                      <Button variant="outline" size="sm" onClick={() => void copyStreamLink(entry.path)}>
                        <Copy />
                        {t("explorer.details.copy_link")}
                      </Button>
                    )}
                    {has_nzb && (
                      <Button variant="outline" size="sm" asChild>
                        <a href={`/api/v1/files/${id}/nzb`} download>
                          <FileArchive />
                          {t("explorer.details.export_nzb")}
                        </a>
                      </Button>
                    )}
                    {usenet && (
                      <>
                        <Button variant="outline" size="sm" onClick={() => actions.check(id)}>
                          <Stethoscope />
                          {t("explorer.details.recheck")}
                        </Button>
                        <ConfirmButton
                          variant="outline"
                          disabled={repair.isPending}
                          label={
                            <>
                              <Wrench />
                              {t("explorer.details.repair")}
                            </>
                          }
                          title={t("explorer.details.repair_title")}
                          message={t("explorer.details.repair_message")}
                          confirm={t("explorer.details.repair")}
                          onConfirm={() => repair.mutate()}
                        />
                      </>
                    )}
                    {media?.available && (
                      <Button variant="outline" size="sm" disabled={analyze.isPending || media.pending} onClick={() => analyze.mutate()}>
                        <ScanSearch />
                        {media.info || media.outcome ? t("explorer.details.reanalyze") : t("explorer.details.analyze")}
                      </Button>
                    )}
                    <Button variant="outline" size="sm" onClick={() => onRemove(entry)}>
                      <Trash2 />
                      {t("explorer.action.remove")}
                    </Button>
                  </div>
                  {file && <KeptFile id={id} torrent={isTorrent(entry)} />}
                  {entry.hosted && <HostedAccess hosted={entry.hosted} />}
                  {entry.hosted && <HostedFileHealth id={id} down={isDown(entry)} />}
                  {usenet && <FilePin key={id} id={id} />}
                  {usenet && <Par2Actions id={id} hasNzb={has_nzb} />}
                  <div className="grid gap-6">
                    <dl className="grid grid-cols-[auto_1fr] content-start gap-x-4 gap-y-1.5">
                      <Fact label={t("explorer.details.kind")}>
                        {entry.kind === "directory"
                          ? t("explorer.details.kind_folder")
                          : entry.storage === "multipart"
                            ? t("explorer.details.kind_multipart")
                            : t("explorer.details.kind_file")}
                      </Fact>
                      {isTorrent(entry) && (
                        <Fact label={t("explorer.details.source")}>
                          {entry.hosted ? t("explorer.hosted.source", { service: serviceNames[entry.hosted.service] }) : t("explorer.hosted.source_unknown")}
                        </Fact>
                      )}
                      {entry.hosted && (
                        <Fact label={t("explorer.hosted.account")}>
                          <Link to="/settings/debrid" state={TO_TITLE} className={inlineLink}>
                            {entry.hosted.account_name ?? t("explorer.hosted.account_removed")}
                          </Link>
                        </Fact>
                      )}
                      {/* A folder has no size of its own; Contents gives its total. */}
                      {(entry.size != null || entry.kind !== "directory") && (
                        <Fact label={t("explorer.details.size")}>{entry.size != null ? bytes(entry.size) : "–"}</Fact>
                      )}
                      {entry.kind !== "directory" && !isTorrent(entry) && (
                        <Fact label={t("explorer.details.encrypted")}>
                          {entry.encrypted ? t("explorer.details.encrypted_yes") : t("explorer.details.encrypted_no")}
                        </Fact>
                      )}
                      {contents && (
                        <Fact label={t("explorer.details.contents")}>
                          {t("explorer.details.contents_files_in_folders", {
                            count: contents.files,
                            in_folders: t("explorer.details.contents_in_folders", { count: contents.directories }),
                            size: bytes(contents.bytes),
                          })}
                        </Fact>
                      )}
                      {entry.added && <Fact label={t("explorer.details.added")}>{stamp(entry.added)}</Fact>}
                      {entry.kind !== "directory" && entry.state && (
                        <Fact label={t("explorer.details.health")}>
                          <HealthStatus entry={entry} />
                        </Fact>
                      )}
                      {entry.last_check && <Fact label={t("explorer.details.last_check")}>{stamp(entry.last_check)}</Fact>}
                      {entry.next_check && <Fact label={t("explorer.details.next_check")}>{stamp(entry.next_check)}</Fact>}
                      {segments && (
                        <Fact label={t("explorer.details.segments")}>
                          {segments.parts > 1
                            ? t("explorer.details.segments_parts", { segments: segments.segments, count: segments.parts })
                            : num(segments.segments)}
                          {segments.missing > 0 && (
                            <span className="text-destructive"> · {t("explorer.details.missing", { count: segments.missing })}</span>
                          )}
                          {segments.corrupt > 0 && (
                            <span className="text-destructive"> · {t("explorer.details.corrupt", { count: segments.corrupt })}</span>
                          )}
                        </Fact>
                      )}
                      {job && (
                        <Fact label={t("explorer.details.job")}>
                          <span className="break-all">{job.name}</span>
                          <span className="text-muted-foreground"> · {t(jobStates[job.status])}</span>
                        </Fact>
                      )}
                      {/* The job of a torrent has no NZB. */}
                      {job && has_nzb && <Fact label={t("explorer.details.nzb")}>{job.file_name}</Fact>}
                      {(job?.category ?? entry.category) && (
                        <Fact label={t("explorer.details.category")}>{job?.category ?? entry.category}</Fact>
                      )}
                      <Fact label={t("explorer.details.id")}>
                        <span className="font-mono text-xs">{id}</span>
                      </Fact>
                    </dl>
                    <div className="min-w-0 space-y-4">
                      {media && <Media media={media} />}
                      {file && <ReadHistory id={id} />}
                      <div>
                        <h3 className="text-muted-foreground mb-1.5 text-xs font-medium tracking-wide uppercase">
                          {t("explorer.details.mount_paths")}
                        </h3>
                        {links.length === 0 ? (
                          <p className="text-muted-foreground">{t("explorer.details.no_mount_path")}</p>
                        ) : (
                          <ul className="space-y-0.5">
                            {links.map((l) => (
                              <li key={l} className="font-mono text-xs break-all">
                                {l}
                              </li>
                            ))}
                          </ul>
                        )}
                      </div>
                      {!isTorrent(entry) && (
                        <div>
                          <h3 className="text-muted-foreground mb-1.5 text-xs font-medium tracking-wide uppercase">
                            {t("explorer.details.health_history")}
                          </h3>
                          {checks.length === 0 ? (
                            <p className="text-muted-foreground">{t("explorer.details.not_checked")}</p>
                          ) : (
                            <ul className="space-y-1">
                              {checks.map((c) => (
                                <li key={c.created_at} className="flex items-baseline gap-3">
                                  <span className="text-muted-foreground w-28 shrink-0" title={stamp(c.created_at)}>
                                    {ago(c.created_at)}
                                  </span>
                                  <span className="min-w-0">
                                    <CheckStatus check={c} />
                                    {c.message && (
                                      <span lang="en" className="text-muted-foreground block text-xs break-words">
                                        {c.message}
                                      </span>
                                    )}
                                  </span>
                                </li>
                              ))}
                            </ul>
                          )}
                        </div>
                      )}
                    </div>
                  </div>
                </div>
              );
            })()
          )}
        </div>
      </SheetContent>
    </Sheet>
  );
}

export function Explorer() {
  const { t } = useTranslation();
  const client = useQueryClient();
  // Links from other pages open one file (`?item=<id>&search=<name>`), or search and open a lone hit.
  const [params] = useSearchParams();
  const [mode, setMode] = useState<"tree" | "list">("tree");
  const [search, setSearch] = useState(params.get("search") ?? "");
  const [health, setHealth] = useState<string>(ANY);
  const [showFilters, setShowFilters] = useState(false);
  const [kind, setKind] = useState<string>(ANY);
  const [repair, setRepair] = useState<string>(ANY);
  const [encrypted, setEncrypted] = useState<string>(ANY);
  const [category, setCategory] = useState("");
  const [minSize, setMinSize] = useState("");
  const [within, setWithin] = useState<string>(ANY);
  const [sort, setSort] = useState<NonNullable<Filters["sort"]>>("name");
  const [order, setOrder] = useState<NonNullable<Filters["order"]>>("asc");
  const [offset, setOffset] = useState(0);
  const [selected, setSelected] = useState<string | undefined>(params.get("item") ?? undefined);
  const [playing, setPlaying] = useState<Entry>();
  // Details and the player unmount on close, so Radix cannot hand focus back. Keep the row control that opened the
  // first of them, and return focus to it once both are closed: Details → Play → Escape lands on the row too.
  const returnTo = useRef<Element | null>(null);
  const remember = () => {
    if (selected || playing) return;
    const active = document.activeElement;
    // An item in a row's More actions menu unmounts with the menu; its trigger stays.
    const trigger = active?.closest('[role="menu"]')?.getAttribute("aria-labelledby");
    returnTo.current = (trigger && document.getElementById(trigger)) || active;
  };
  const layered = !!selected || !!playing;
  useEffect(() => {
    if (layered) return;
    const target = returnTo.current;
    returnTo.current = null;
    if (!(target instanceof HTMLElement)) return;
    requestAnimationFrame(() => {
      const lost = !document.activeElement || document.activeElement === document.body;
      if (lost && target.isConnected) target.focus();
    });
  }, [layered]);
  const [removing, setRemoving] = useState<{ id: string; service?: Service }>();
  const [system, setSystem] = useState(false);
  const settings = useSettings().data?.settings;
  const torrents = !!settings && usesTorrents(settings);
  const debridOnly = useDebridOnly();

  const minBytes = typedNumber(minSize) * 1e9;
  const filters: Filters = {
    search: search.trim() || undefined,
    state: health === ANY ? undefined : (health as Filters["state"]),
    kind: kind === ANY ? undefined : (kind as Filters["kind"]),
    repair: repair === ANY ? undefined : (repair as Filters["repair"]),
    encrypted: encrypted === ANY ? undefined : encrypted === "yes",
    category: category.trim() || undefined,
    min_size: Number.isFinite(minBytes) && minBytes > 0 ? Math.round(minBytes) : undefined,
    added_after: within === ANY ? undefined : Date.now() - (WITHIN[within] ?? 0),
  };
  const filtered = Object.values(filters).some((v) => v !== undefined);
  // Filters match files anywhere under /content, so they always show a flat list.
  const flat = mode === "list" || filtered;
  // Round the time filter so the query key does not change every render.
  const listQuery = {
    ...filters,
    added_after: filters.added_after && Math.floor(filters.added_after / 60_000) * 60_000,
    sort,
    order,
    limit: PAGE,
    offset,
  };
  const list = useQuery({
    queryKey: ["files", listQuery],
    queryFn: () => files(listQuery),
    enabled: flat,
    placeholderData: keepPreviousData,
    refetchInterval: (q) => q.state.data?.entries.some((e) => e.pin_state === "pinning" || e.pin_state === "queued") ? 5000 : 30000,
  });
  const [pick, setPick] = useState(params.has("search") && !params.has("item"));
  if (pick && list.data && !list.isPlaceholderData) {
    setPick(false);
    if (list.data.entries.length === 1) setSelected(list.data.entries[0]?.item_id ?? undefined);
  }

  const reset = <T,>(set: (v: T) => void) => (v: T) => {
    set(v);
    setOffset(0);
  };
  // A removal can take the open details item with it; close them when they show a removed item, or when their path is
  // at or under the removed path. Details still loading have no cached path; the refetch below gets a 404 for those,
  // and Details closes itself.
  const removed = (ids: string[], path: string) => {
    // Read the current selection, not the one from the render where the removal started.
    setSelected((current) => {
      if (current && ids.includes(current)) return undefined;
      const open = current && client.getQueryData<Schemas["FileDetails"]>(["file", current])?.entry.path;
      return open && (open === path || open.startsWith(`${path}/`)) ? undefined : current;
    });
    void client.invalidateQueries({ queryKey: ["files"] });
    void client.invalidateQueries({ queryKey: ["file"] });
    void client.invalidateQueries({ queryKey: ["removal"] });
  };
  const actions: Actions = {
    play: (e) => {
      remember();
      setPlaying(e);
    },
    remove: (e) => setRemoving(e.item_id ? { id: e.item_id, service: e.hosted?.service } : undefined),
    select: (e) => {
      remember();
      setSelected(e.item_id ?? undefined);
    },
    check: (id) =>
      void body(api.POST("/api/v1/files/{id}/check", { params: { path: { id } } }))
        .then(() => {
          toast.success(t("explorer.toast.check_started"));
          window.setTimeout(() => {
            void client.invalidateQueries({ queryKey: ["files"] });
            void client.invalidateQueries({ queryKey: ["file", id] });
          }, 3000);
        })
        .catch((e: Error) => toast.error(e.message)),
  };
  const clearFilters = () => {
    setSearch("");
    setHealth(ANY);
    setKind(ANY);
    setRepair(ANY);
    setEncrypted(ANY);
    setCategory("");
    setMinSize("");
    setWithin(ANY);
    setOffset(0);
  };

  const header = (
    <TableHeader>
      <TableRow>
        <TableHead>{t("explorer.column.name")}</TableHead>
        <TableHead className="w-8 sm:w-32">
          <span className="sr-only sm:not-sr-only">{t("explorer.column.health")}</span>
        </TableHead>
        {/* Long labels (German) wrap instead of running into the next head; a wider column would cost Name its room. */}
        <TableHead className={cn("w-28 whitespace-normal", column.nextCheck)}>{t("explorer.column.next_check")}</TableHead>
        <TableHead className={cn("w-28 whitespace-normal", column.added)}>{t("explorer.column.added")}</TableHead>
        <TableHead className={cn("w-24 text-right", column.size)}>{t("explorer.column.size")}</TableHead>
        <TableHead className="w-20">
          <span className="sr-only">{t("common.actions")}</span>
        </TableHead>
      </TableRow>
    </TableHeader>
  );

  return (
    <>
      <PageHeader title={t("explorer.title")} description={t("explorer.description")} />
      <div className="mb-3 flex flex-wrap items-center gap-2">
        <div className="relative min-w-full flex-1 sm:min-w-56">
          <Search className="text-muted-foreground pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2" aria-hidden />
          <Input
            className="pl-8"
            placeholder={t("explorer.search")}
            aria-label={t("explorer.search")}
            value={search}
            onChange={(e) => reset(setSearch)(e.target.value)}
          />
        </div>
        {/* Grouped so phones get one row for filtering and one for viewing instead of a ragged wrap. */}
        <div className="flex items-center gap-2">
          {/* These are the states of Usenet files. A filter in use stays, so it can be taken back. */}
          {(!debridOnly || health !== ANY) && (
            <Select value={health} onValueChange={reset(setHealth)}>
              <SelectTrigger className="w-36" aria-label={t("explorer.filter.health")}>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ANY}>{t("explorer.filter.any_health")}</SelectItem>
                {Object.entries(healthStates).map(([value, label]) => (
                  <SelectItem key={value} value={value}>
                    {t(label)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          )}
          <Button variant={showFilters ? "secondary" : "outline"} onClick={() => setShowFilters((s) => !s)}>
            <SlidersHorizontal />
            {t("explorer.filter.button")}
          </Button>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <ToggleGroup
            type="single"
            variant="outline"
            aria-label={t("explorer.view.label")}
            value={flat ? "list" : "tree"}
            onValueChange={(v) => v && setMode(v as "tree" | "list")}
          >
            <ToggleGroupItem value="tree" disabled={filtered} className="data-[state=on]:bg-primary/15 data-[state=on]:text-primary px-3">
              {t("explorer.view.tree")}
            </ToggleGroupItem>
            <ToggleGroupItem value="list" className="data-[state=on]:bg-primary/15 data-[state=on]:text-primary px-3">
              {t("explorer.view.list")}
            </ToggleGroupItem>
          </ToggleGroup>
          <div className="flex items-center gap-2">
            <Select value={sort} onValueChange={(v) => reset(setSort)(v as typeof sort)}>
              <SelectTrigger className="w-28 sm:w-32" aria-label={t("explorer.sort.label")}>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="name">{t("explorer.sort.name")}</SelectItem>
                <SelectItem value="size">{t("explorer.sort.size")}</SelectItem>
                <SelectItem value="added">{t("explorer.sort.added")}</SelectItem>
              </SelectContent>
            </Select>
            <IconButton
              variant="outline"
              size="icon"
              label={order === "asc" ? t("explorer.sort.descending") : t("explorer.sort.ascending")}
              onClick={() => reset(setOrder)(order === "asc" ? "desc" : "asc")}
            >
              {order === "asc" ? <ArrowUpNarrowWide /> : <ArrowDownNarrowWide />}
            </IconButton>
          </div>
          <IconButton variant="outline" size="icon" label={t("explorer.refresh")} onClick={() => void client.invalidateQueries({ queryKey: ["files"] })}>
            <RefreshCw />
          </IconButton>
        </div>
        {!flat && (
          <div className="flex items-center gap-2">
            <Switch id="system" checked={system} onCheckedChange={setSystem} />
            <Label htmlFor="system">{t("explorer.system.label")}</Label>
            <InfoTip label={t("explorer.system.about")}>{t("explorer.system.hint")}</InfoTip>
          </div>
        )}
      </div>
      {showFilters && (
        <div className="bg-card mb-3 flex flex-wrap items-end gap-3 rounded-lg border p-3">
          <div className="space-y-1">
            <Label htmlFor="kind">{t("explorer.filter.kind")}</Label>
            <Select value={kind} onValueChange={reset(setKind)}>
              <SelectTrigger id="kind" className="w-40">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ANY}>{t("explorer.filter.any_kind")}</SelectItem>
                <SelectItem value="nzb_file">{t("explorer.filter.kind_file")}</SelectItem>
                <SelectItem value="multipart">{t("explorer.filter.kind_multipart")}</SelectItem>
                {torrents && <SelectItem value="torrent_file">{t("explorer.filter.kind_torrent")}</SelectItem>}
                <SelectItem value="directory">{t("explorer.filter.kind_folder")}</SelectItem>
              </SelectContent>
            </Select>
          </div>
          <div className="space-y-1">
            <Label htmlFor="repair">{t("explorer.filter.repair")}</Label>
            <Select value={repair} onValueChange={reset(setRepair)}>
              <SelectTrigger id="repair" className="w-36">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ANY}>{t("explorer.filter.any_repair")}</SelectItem>
                {Object.entries(checkRepairs).map(([value, label]) => (
                  <SelectItem key={value} value={value}>
                    {label ? t(label) : t("explorer.filter.repair_none")}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <div className="space-y-1">
            <Label htmlFor="encryption">{t("explorer.filter.encryption")}</Label>
            <Select value={encrypted} onValueChange={reset(setEncrypted)}>
              <SelectTrigger id="encryption" className="w-36">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ANY}>{t("explorer.filter.any_encryption")}</SelectItem>
                <SelectItem value="yes">{t("explorer.filter.encrypted")}</SelectItem>
                <SelectItem value="no">{t("explorer.filter.not_encrypted")}</SelectItem>
              </SelectContent>
            </Select>
          </div>
          <div className="space-y-1">
            <Label htmlFor="category">{t("explorer.filter.category")}</Label>
            <Input id="category" className="w-36" value={category} onChange={(e) => reset(setCategory)(e.target.value)} />
          </div>
          <div className="space-y-1">
            <Label htmlFor="min-size">{t("explorer.filter.min_size")}</Label>
            <Input
              id="min-size"
              className="w-28"
              inputMode="decimal"
              value={minSize}
              onChange={(e) => reset(setMinSize)(e.target.value)}
            />
          </div>
          <div className="space-y-1">
            <Label htmlFor="added">{t("explorer.filter.added")}</Label>
            <Select value={within} onValueChange={reset(setWithin)}>
              <SelectTrigger id="added" className="w-36">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value={ANY}>{t("explorer.filter.any_time")}</SelectItem>
                <SelectItem value="24h">{t("explorer.filter.last_24h")}</SelectItem>
                <SelectItem value="7d">{t("explorer.filter.last_7d")}</SelectItem>
                <SelectItem value="30d">{t("explorer.filter.last_30d")}</SelectItem>
              </SelectContent>
            </Select>
          </div>
          {filtered && (
            <Button variant="ghost" onClick={clearFilters}>
              <X />
              {t("common.clear_filters")}
            </Button>
          )}
        </div>
      )}
      {flat ? (
        list.isPending ? (
          <Loading />
        ) : !list.data ? (
          <Failure error={list.error} />
        ) : list.data.total === 0 && !filtered ? (
          <>
            <NotRefreshed query={list} className="mb-3" />
            <Empty title={t("explorer.empty.title")}>{t("explorer.empty.description")}</Empty>
          </>
        ) : (
          <>
            <NotRefreshed query={list} className="mb-3" />
            {list.data.total > 0 && (
              <p className="text-muted-foreground mb-2 tabular-nums">
                {offset === 0 && list.data.entries.length >= list.data.total
                  ? t("explorer.list.matching", { count: list.data.total })
                  : t("explorer.list.showing", {
                      count: list.data.total,
                      first: offset + 1,
                      last: offset + list.data.entries.length,
                    })}
              </p>
            )}
            <Panel className={cn(list.isFetching && "opacity-80")}>
              <Table className="table-fixed">
                {header}
                <TableBody>
                  {list.data.total === 0 && (
                    <MessageRow depth={0} rowClassName="[&>td]:hover:bg-inherit" className="py-10">
                      <p className="font-medium">{t("common.no_results")}</p>
                      <p className="text-muted-foreground mt-1">
                        {filters.search
                          ? t("explorer.list.no_match", { term: filters.search })
                          : t("explorer.list.no_match_filters")}
                      </p>
                      <Button variant="outline" size="sm" className="mt-4" onClick={clearFilters}>
                        {t("common.clear_filters")}
                      </Button>
                    </MessageRow>
                  )}
                  {list.data.entries.map((entry) => (
                    <TableRow key={entry.path} data-state={entry.item_id === selected ? "selected" : undefined}>
                      <Cells
                        entry={entry}
                        actions={actions}
                        name={
                          <button
                            type="button"
                            className="w-full min-w-0 text-left"
                            onClick={() => entry.item_id && actions.select(entry)}
                          >
                            <Name
                              entry={entry}
                              detail={
                                <span className="text-muted-foreground block truncate font-mono text-xs" title={entry.path}>
                                  {entry.path}
                                </span>
                              }
                            />
                          </button>
                        }
                      />
                    </TableRow>
                  ))}
                </TableBody>
              </Table>
            </Panel>
            <Pager offset={offset} more={offset + PAGE < list.data.total} onChange={setOffset} />
          </>
        )
      ) : (
        <Panel>
          <Table className="table-fixed">
            {header}
            <TableBody>
              <TreeRows path="/" depth={0} sort={{ sort, order }} actions={actions} selected={selected} system={system} />
            </TableBody>
          </Table>
        </Panel>
      )}
      {selected && (
        <Details
          key={selected}
          id={selected}
          actions={actions}
          onClose={() => setSelected(undefined)}
          onRemove={actions.remove}
        />
      )}
      {removing && (
        <RemoveDialog
          key={`remove-${removing.id}`}
          id={removing.id}
          service={removing.service}
          open
          onOpenChange={(open) => !open && setRemoving(undefined)}
          onRemoved={removed}
        />
      )}
      {playing && <Player entry={playing} onClose={() => setPlaying(undefined)} />}
    </>
  );
}
