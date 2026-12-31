import {
  type CollisionDetection,
  DndContext,
  type DragEndEvent,
  KeyboardSensor,
  type UniqueIdentifier,
  PointerSensor,
  pointerWithin,
  rectIntersection,
  useDraggable,
  useDroppable,
  useSensor,
  useSensors,
} from "@dnd-kit/core";
import { CSS } from "@dnd-kit/utilities";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  ArrowDown,
  ArrowDownToLine,
  ArrowUp,
  Ellipsis,
  Gauge,
  GripVertical,
  Info,
  Loader2,
  Pencil,
  Plus,
  RotateCcw,
  Trash2,
} from "lucide-react";
import {
  type CSSProperties,
  type FormEvent,
  Fragment,
  type ReactNode,
  type RefObject,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
} from "react";
import { Trans, useTranslation } from "react-i18next";
import { api, body, type Schemas } from "../api/client";
import { draftRevision, type Editing, rebased, staleEntry, StaleSettings, useCatalog, usePatchSettings, useSettings } from "../settings";
import { cn } from "@/lib/utils";
import { Alert, AlertDescription } from "@/components/ui/alert";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { useOutdated } from "../connection";
import { ago, bytes, duration, gigabytes, mbps, monthDay } from "../format";
import type { MessageKey } from "../i18n";
import { Empty, Failure, Field, IconButton, InfoTip, Loading, ReadFailure, SettingsSection, Status, type Tone } from "../ui";
import { active, speedConnections, speedDepth } from "../speed-test";
import { ProviderProxy } from "./provider-proxy";
import { blankProvider, ProviderSheet } from "./provider-sheet";
import { ProviderTestDialog, type TestTarget, useProviderTests } from "./provider-test-dialog";

type Provider = Schemas["Provider"];
type Usage = Schemas["ProviderUsage"];
type ConnectionStatus = Schemas["ProviderStatus"];

const USAGE = ["provider-usage"];
const STATUS = ["provider-status"];

/** The level under the pointer; keyboard drags have no pointer and fall back to overlap. */
const collision: CollisionDetection = (args) => {
  const hits = pointerWithin(args);
  return hits.length > 0 ? hits : rectIntersection(args);
};

/** Renumbers priorities 0, 1, 2… keeping their order, so levels stay contiguous. */
function compact(providers: Provider[]): Provider[] {
  const levels = [...new Set(providers.map((p) => p.priority))].sort((a, b) => a - b);
  return providers.map((p) => ({ ...p, priority: levels.indexOf(p.priority) }));
}

function levelsOf(providers: Provider[]): Provider[][] {
  const levels = new Map<number, Provider[]>();
  for (const p of providers) levels.set(p.priority, [...(levels.get(p.priority) ?? []), p]);
  return [...levels.entries()].sort(([a], [b]) => a - b).map(([, list]) => list);
}

type Lane = { color: string; ids: string[]; first: number; last: number };

/** Lane spacing in the backbone gutter, in px. */
const LANE = 12;

/** One lane per backbone shared by 2+ providers, shortest span innermost so lanes nest. */
function lanesOf(ordered: Provider[], colors: Map<string, string>): Lane[] {
  const groups = new Map<string, Lane>();
  ordered.forEach((p, i) => {
    const color = p.backbone ? colors.get(p.backbone) : undefined;
    if (!p.backbone || !color) return;
    const lane = groups.get(p.backbone) ?? { color, ids: [], first: i, last: i };
    lane.ids.push(p.id);
    lane.last = i;
    groups.set(p.backbone, lane);
  });
  return [...groups.values()].filter((l) => l.ids.length > 1).sort((a, b) => a.last - a.first - (b.last - b.first));
}

export function Providers({ title, description }: { title: string; description: string }) {
  const { t } = useTranslation();
  const settings = useSettings();
  const catalog = useCatalog();
  const save = usePatchSettings();
  const [editing, setEditing] = useState<Editing<Provider> | null>(null);
  const tests = useProviderTests();
  const [testing, setTesting] = useState<TestTarget | null>(null);
  const [resetting, setResetting] = useState<Provider | null>(null);
  const [removing, setRemoving] = useState<Provider | null>(null);
  const [dragging, setDragging] = useState(false);
  const rows = useRef(new Map<string, HTMLElement>());
  // A move from a row menu remounts the row in its new level; focus follows it to the new row's menu button.
  const moving = useRef<string | null>(null);
  // A drag starts over its own level; announcing that would replace "Picked up …" in the live region.
  const pickedUp = useRef(false);
  const usage = useQuery({
    queryKey: USAGE,
    queryFn: () => body(api.GET("/api/v1/provider-usage")),
    refetchInterval: 10_000,
  });
  const status = useQuery({
    queryKey: STATUS,
    queryFn: () => body(api.GET("/api/v1/providers/status")),
    refetchInterval: 5_000,
  });
  const outdated = useOutdated();
  const queryClient = useQueryClient();
  // A test spends quota and leases connections: read both again once the job it ran in ends.
  const job = tests.data?.job;
  const ran = useRef<string | null>(null);
  useEffect(() => {
    if (!job) return;
    if (active(job.state)) ran.current = job.id;
    else if (ran.current === job.id) {
      ran.current = null;
      void queryClient.invalidateQueries({ queryKey: USAGE });
      void queryClient.invalidateQueries({ queryKey: STATUS });
    }
  }, [job, queryClient]);
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 5 } }),
    useSensor(KeyboardSensor),
  );

  // A failed refresh keeps the cached data, and with it an open editor. Settings shows its own error above.
  if (!settings.data || !catalog.data)
    return (
      <SettingsSection title={title} description={description}>
        {settings.isError ? <Failure error={settings.error} /> : catalog.isError ? <Failure error={catalog.error} /> : <Loading />}
      </SettingsSection>
    );

  const view = settings.data;
  const locked = view.locked.some((path) => path === "providers" || path.startsWith("providers."));
  // Show the pending save at once, so a drop does not snap back while it saves.
  const providers = (save.isPending ? save.variables?.changes.providers : undefined) ?? view.settings.providers;
  const levels = levelsOf(providers);
  const backbones = new Map(catalog.data.backbones.map((b) => [b.id, b.name]));
  // Hue by catalog position, so a backbone keeps its color across visits.
  const colors = new Map(
    catalog.data.backbones.map((b, i, all) => [b.id, `oklch(0.66 0.15 ${Math.round(20 + (i * 360) / all.length)})`]),
  );
  const lanes = lanesOf(levels.flat(), colors);
  // The sheet does not edit the priority, so a move elsewhere does not touch its draft.
  const now = view.settings.providers.find((p) => p.id === editing?.initial.id);
  if (editing && !editing.saved && !editing.stored && now) setEditing({ ...editing, stored: true });
  const stale =
    editing && !save.isPending ? staleEntry(editing, now && { ...now, priority: editing.initial.priority }) : null;
  const busy = active(job?.state);
  const speeds = tests.data?.speeds ?? {};
  const add = () => {
    save.reset();
    setEditing({ initial: blankProvider(), saved: false, revision: view.revision });
  };

  const store = (
    next: Provider[],
    on: { revision?: string; success?: () => void; error?: (error: Error) => void; settled?: () => void } = {},
  ) => {
    // Only the list, on the revision it was read at: a stale page must not revert the
    // proxy or any other setting saved elsewhere.
    save.mutate({ revision: on.revision ?? view.revision, changes: { providers: compact(next) } }, {
      onSuccess: () => {
        void queryClient.invalidateQueries({ queryKey: STATUS });
        on.success?.();
      },
      onError: on.error,
      onSettled: on.settled,
    });
  };
  /**
   * After a menu move saves or fails, a failed save puts the row back in its old level and remounts it, which drops
   * the focus its menu button had. Give focus to the row's menu button again, but only when focus was lost: the user
   * may have moved on while the save ran.
   */
  const keepFocus = (id: UniqueIdentifier) => () =>
    requestAnimationFrame(() => {
      const active = document.activeElement;
      if (active && active !== document.body && active.isConnected) return;
      rows.current.get(String(id))?.querySelector<HTMLElement>("[data-row-menu]")?.focus();
    });
  const nameOf = (id: UniqueIdentifier) => providers.find((p) => p.id === id)?.name ?? "";
  const levelOf = (id: UniqueIdentifier) => levels.findIndex((level) => level.some((p) => p.id === id));
  /** The level a drop on `over` moves provider `id` to, or null when it stays where it is. */
  const targetOf = (id: UniqueIdentifier, over: UniqueIdentifier | undefined): number | null => {
    if (over === undefined) return null;
    const from = levelOf(id);
    const to = over === "new" ? levels.length : Number(over);
    // Alone on the last level, a new level is the same level.
    const alone = from === levels.length - 1 && levels[from]?.length === 1;
    return from < 0 || to === from || (to === levels.length && alone) ? null : to;
  };
  /** The list after moving a provider to level `target` (`levels.length` is a new level). */
  const moved = (id: UniqueIdentifier, target: number) =>
    // On compacted priorities, so level index and priority agree. Compacting again closes any gap the move leaves.
    compact(compact(providers).map((p) => (p.id === id ? { ...p, priority: target } : p)));
  /** Moves a provider to level `target` and saves at once, like a drop. */
  const move = (id: UniqueIdentifier, target: number, settled?: () => void) =>
    store(moved(id, target), { settled });
  const onDragEnd = ({ active, over }: DragEndEvent) => {
    setDragging(false);
    const target = targetOf(active.id, over?.id);
    if (target !== null) move(active.id, target);
  };
  // Screen readers hear provider and level names; a cancel never sounds like a save.
  const stays = (id: UniqueIdentifier, cancelled: boolean) => {
    const name = nameOf(id);
    const level = levelOf(id);
    if (cancelled)
      return level === 0
        ? t("providers.dnd.cancelled_primary", { name })
        : t("providers.dnd.cancelled_fallback", { name, level });
    return level === 0 ? t("providers.dnd.stays_primary", { name }) : t("providers.dnd.stays_fallback", { name, level });
  };
  const accessibility = {
    screenReaderInstructions: { draggable: t("providers.dnd.instructions") },
    announcements: {
      onDragStart: ({ active }: { active: { id: UniqueIdentifier } }) => {
        pickedUp.current = true;
        const name = nameOf(active.id);
        const level = levelOf(active.id);
        return level === 0 ? t("providers.dnd.start_primary", { name }) : t("providers.dnd.start_fallback", { name, level });
      },
      onDragOver: ({ active, over }: { active: { id: UniqueIdentifier }; over: { id: UniqueIdentifier } | null }) => {
        const name = nameOf(active.id);
        const first = pickedUp.current;
        pickedUp.current = false;
        if (first && over && String(over.id) === String(levelOf(active.id))) return undefined;
        if (!over) return t("providers.dnd.over_none", { name });
        if (over.id === "new") return t("providers.dnd.over_new", { name });
        const level = Number(over.id);
        return level === 0 ? t("providers.dnd.over_primary", { name }) : t("providers.dnd.over_fallback", { name, level });
      },
      onDragEnd: ({ active, over }: { active: { id: UniqueIdentifier }; over: { id: UniqueIdentifier } | null }) => {
        const name = nameOf(active.id);
        const target = targetOf(active.id, over?.id);
        if (target === null) return stays(active.id, false);
        if (target === levels.length) return t("providers.dnd.moved_new", { name });
        // The level it lands on once the move closes gaps: the last provider of Primary dropped on Fallback 1 is Primary.
        const level = moved(active.id, target).find((p) => p.id === active.id)?.priority ?? target;
        return level === 0 ? t("providers.dnd.moved_primary", { name }) : t("providers.dnd.moved_fallback", { name, level });
      },
      onDragCancel: ({ active }: { active: { id: UniqueIdentifier } }) => stays(active.id, true),
    },
  };
  const onSave = (provider: Provider) => {
    if (!editing) return;
    // The list knows the levels, not the draft: they may have moved since the sheet opened. A new provider goes last.
    const next = editing.saved
      ? providers.map((p) => (p.id === provider.id ? { ...provider, priority: p.priority } : p))
      : [...compact(providers), { ...provider, priority: levels.length }];
    store(next, {
      revision: draftRevision(editing, provider.password !== editing.initial.password, view.revision),
      success: () => setEditing((current) => (current?.initial === editing.initial ? null : current)),
      error: (error) => {
        if (error instanceof StaleSettings) rebase();
      },
    });
  };
  const rebase = () => setEditing((current) => (current && current.initial === editing?.initial ? rebased(current, queryClient) : current));

  return (
    <SettingsSection
      title={title}
      description={description}
      actions={
        <>
          {job && (
            <Button variant="outline" onClick={() => setTesting({ view: true, job: job.id })}>
              {busy ? <Loader2 className="animate-spin" /> : <Gauge />}
              {busy ? t("providers.test_running") : t("providers.last_test")}
            </Button>
          )}
          <Button disabled={locked} onClick={add}>
            <Plus />
            {t("providers.add")}
          </Button>
        </>
      }
    >
      <p className="text-muted-foreground">
        {t("providers.intro")} <InfoTip label={t("providers.backbones.label")}>{t("providers.backbones.tip")}</InfoTip>
      </p>
      {locked && (
        <Alert>
          <Info />
          <AlertDescription>{t("providers.locked")}</AlertDescription>
        </Alert>
      )}
      <ReadFailure query={[catalog, status, usage]} />
      {save.isError && editing === null && <Failure error={save.error} />}

      {providers.length === 0 ? (
        <Empty
          title={t("providers.empty.title")}
          action={
            !locked && (
              <Button variant="outline" onClick={add}>
                <Plus />
                {t("providers.add")}
              </Button>
            )
          }
        >
          {t("providers.empty.description")}
        </Empty>
      ) : (
        <DndContext
          sensors={sensors}
          accessibility={accessibility}
          collisionDetection={collision}
          onDragStart={() => setDragging(true)}
          onDragCancel={() => setDragging(false)}
          onDragEnd={onDragEnd}
        >
          <div
            className="relative flex flex-col sm:pr-(--lanes)"
            style={{ "--lanes": `${lanes.length > 0 ? lanes.length * LANE + 4 : 0}px` } as CSSProperties}
          >
            {levels.map((level, i) => (
              <Fragment key={i}>
                {i > 0 && (
                  <div className="text-muted-foreground flex items-center gap-1.5 py-1.5 pl-4 text-xs">
                    <ArrowDown className="size-3.5" />
                    {t("providers.level.still_missing")}
                  </div>
                )}
                <Level id={String(i)} title={i === 0 ? t("providers.level.primary") : t("providers.level.fallback", { level: i })} disabled={locked || save.isPending}>
                  {level.map((p) => {
                    const twin = levels
                      .slice(0, i)
                      .flat()
                      .find((q) => q.enabled && p.backbone != null && q.backbone === p.backbone);
                    return (
                      <Row
                        key={p.id}
                        provider={p}
                        backbone={p.backbone ? backbones.get(p.backbone) : undefined}
                        color={p.backbone ? colors.get(p.backbone) : undefined}
                        twin={twin?.name}
                        rows={rows}
                        speed={speeds[p.id]}
                        usage={usage.data?.providers[p.id]}
                        status={status.data?.find((s) => s.id === p.id)}
                        old={outdated || status.isError}
                        disabled={locked}
                        saving={save.isPending}
                      >
                        <IconButton
                          label={t("providers.row.speed_test", { name: p.name })}
                          disabled={busy}
                          onClick={() => setTesting({ view: false, id: p.id, name: p.name, enabled: p.enabled })}
                        >
                          <Gauge />
                        </IconButton>
                        <IconButton
                          label={t("providers.row.edit", { name: p.name })}
                          disabled={locked}
                          // Not `disabled`: a sheet cancelled while its save runs gives focus back to this button.
                          aria-disabled={save.isPending}
                          className="aria-disabled:opacity-50"
                          onClick={() => {
                            if (save.isPending) return;
                            save.reset();
                            setEditing({ initial: p, saved: true, revision: view.revision });
                          }}
                        >
                          <Pencil />
                        </IconButton>
                        {(p.quota || !locked) && (
                          <DropdownMenu>
                            <DropdownMenuTrigger asChild>
                              <IconButton data-row-menu label={t("common.more_actions", { name: p.name })}>
                                <Ellipsis />
                              </IconButton>
                            </DropdownMenuTrigger>
                            <DropdownMenuContent
                              align="end"
                              onCloseAutoFocus={(event) => {
                                if (moving.current !== p.id) return;
                                moving.current = null;
                                const next = rows.current.get(p.id)?.querySelector<HTMLElement>("[data-row-menu]");
                                if (!next) return;
                                event.preventDefault();
                                next.focus();
                              }}
                            >
                              {/* The same moves as drag and drop, without dragging. */}
                              {!locked && i > 0 && (
                                <DropdownMenuItem
                                  disabled={save.isPending}
                                  onSelect={() => {
                                    moving.current = p.id;
                                    move(p.id, i - 1, keepFocus(p.id));
                                  }}
                                >
                                  <ArrowUp />
                                  {t("providers.row.move_up")}
                                </DropdownMenuItem>
                              )}
                              {!locked && i < levels.length - 1 && (
                                <DropdownMenuItem
                                  disabled={save.isPending}
                                  onSelect={() => {
                                    moving.current = p.id;
                                    move(p.id, i + 1, keepFocus(p.id));
                                  }}
                                >
                                  <ArrowDown />
                                  {t("providers.row.move_down")}
                                </DropdownMenuItem>
                              )}
                              {!locked && (i < levels.length - 1 || level.length > 1) && (
                                <DropdownMenuItem
                                  disabled={save.isPending}
                                  onSelect={() => {
                                    moving.current = p.id;
                                    move(p.id, levels.length, keepFocus(p.id));
                                  }}
                                >
                                  <ArrowDownToLine />
                                  {t("providers.row.move_new")}
                                </DropdownMenuItem>
                              )}
                              {!locked && (levels.length > 1 || level.length > 1) && <DropdownMenuSeparator />}
                              {p.quota && (
                                <DropdownMenuItem onSelect={() => setResetting(p)}>
                                  <RotateCcw />
                                  {t("providers.reset.action")}
                                </DropdownMenuItem>
                              )}
                              {p.quota && !locked && <DropdownMenuSeparator />}
                              {!locked && (
                                <DropdownMenuItem variant="destructive" onSelect={() => setRemoving(p)}>
                                  <Trash2 />
                                  {t("common.remove")}
                                </DropdownMenuItem>
                              )}
                            </DropdownMenuContent>
                          </DropdownMenu>
                        )}
                      </Row>
                    );
                  })}
                </Level>
              </Fragment>
            ))}
            {!locked && <NewLevel />}
            <Lanes lanes={lanes} rows={rows} hidden={dragging} />
          </div>
        </DndContext>
      )}
      <ProviderProxy
        view={view}
        locked={(path) => view.locked.some((l) => l === path || path.startsWith(`${l}.`) || l.startsWith(`${path}.`))}
      />

      <ProviderSheet
        provider={editing?.initial ?? null}
        existing={!!editing?.saved}
        stale={stale}
        catalog={catalog.data}
        error={editing ? save.error : null}
        saving={save.isPending}
        onCheck={save.reset}
        onSuperseded={rebase}
        onSave={onSave}
        onClose={() => {
          // A settled save belongs to the closed sheet; a pending one still reports on the list.
          if (!save.isPending) save.reset();
          setEditing(null);
        }}
      />
      <ProviderTestDialog target={testing} onClose={() => setTesting(null)} />
      <ResetUsageDialog key={resetting?.id} provider={resetting} locked={locked} onClose={() => setResetting(null)} />
      <AlertDialog open={removing !== null} onOpenChange={(open) => !open && setRemoving(null)}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{t("providers.remove.title", { name: removing?.name })}</AlertDialogTitle>
            <AlertDialogDescription>{t("providers.remove.description")}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel>{t("common.cancel")}</AlertDialogCancel>
            <AlertDialogAction
              variant="destructive"
              onClick={() => removing && store(providers.filter((x) => x.id !== removing.id))}
            >
              {t("common.remove")}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </SettingsSection>
  );
}

/** Starts a provider's usage over, optionally from an amount already used and with today as the reset day. */
function ResetUsageDialog({ provider, locked, onClose }: { provider: Provider | null; locked: boolean; onClose: () => void }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [used, setUsed] = useState("");
  const [today, setToday] = useState(false);
  const reset = useMutation({
    mutationFn: ({ id, ...json }: Schemas["ResetUsage"] & { id: string }) =>
      body(api.POST("/api/v1/providers/{id}/usage/reset", { params: { path: { id } }, body: json })),
    onSuccess: (_, { reset_day_today }) => {
      void client.invalidateQueries({ queryKey: USAGE });
      if (reset_day_today) void client.invalidateQueries({ queryKey: ["settings"] });
      onClose();
    },
  });
  const monthly = provider?.quota?.period === "monthly";
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!provider) return;
    reset.mutate({
      id: provider.id,
      used_bytes: Math.round(Number(used || 0) * 1e9),
      reset_day_today: monthly && today && !locked,
    });
  };

  return (
    <Dialog open={provider !== null} onOpenChange={(open) => !open && onClose()}>
      <DialogContent className="sm:max-w-md">
        <form className="space-y-4" onSubmit={submit}>
          <DialogHeader>
            <DialogTitle>{t("providers.reset.title", { name: provider?.name })}</DialogTitle>
            <DialogDescription>{t("providers.reset.description")}</DialogDescription>
          </DialogHeader>
          <Field id="used" label={t("providers.reset.used")} hint={t("providers.reset.used_hint")}>
            {/* A number. i18next-instrument-ignore-next-line */}
            <Input id="used" type="number" min={0} step="any" placeholder="0" value={used} onChange={(e) => setUsed(e.target.value)} />
          </Field>
          {monthly && !locked && (
            <div className="flex items-center gap-3">
              <Switch id="today" checked={today} onCheckedChange={setToday} />
              <Label htmlFor="today">{t("providers.reset.today")}</Label>
            </div>
          )}
          {reset.isError && <Failure error={reset.error} />}
          <DialogFooter>
            <Button type="button" variant="outline" onClick={onClose}>
              {t("common.cancel")}
            </Button>
            <Button disabled={reset.isPending}>
              {reset.isPending && <Loader2 className="animate-spin" />}
              {t("providers.reset.action")}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}

function UsageLine({ usage }: { usage: Usage }) {
  const { t } = useTranslation();
  const share = usage.cap ? Math.min(1, usage.used / usage.cap) : 0;
  return (
    <div className="mt-1.5 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
      {usage.cap != null && (
        <div className="bg-muted h-1.5 w-24 shrink-0 overflow-hidden rounded-full">
          <div
            className={cn("h-full rounded-full", usage.exhausted ? "bg-destructive" : share > 0.9 ? "bg-warning" : "bg-primary/70")}
            style={{ width: `${share * 100}%` }}
          />
        </div>
      )}
      <span className="text-muted-foreground min-w-0 tabular-nums">
        {usage.cap != null
          ? t("providers.usage.of_cap", { used: gigabytes(usage.used), cap: gigabytes(usage.cap) })
          : t("providers.usage.since", { used: bytes(usage.used), date: monthDay(usage.since) })}
        {usage.resets_at != null && usage.cap != null && ` · ${t("providers.usage.resets", { date: monthDay(usage.resets_at) })}`}
      </span>
      {usage.exhausted && <Badge variant="destructive">{t("providers.usage.exhausted")}</Badge>}
    </div>
  );
}

function Level({ id, title, disabled, children }: { id: string; title: string; disabled: boolean; children: ReactNode }) {
  const { setNodeRef, isOver } = useDroppable({ id, disabled });
  return (
    <section
      ref={setNodeRef}
      className={cn("bg-card rounded-lg border transition-colors", isOver && "border-primary bg-primary/5")}
    >
      <h3 className="text-muted-foreground border-b px-4 py-2 text-xs font-medium tracking-wide uppercase">{title}</h3>
      <ul className="divide-y">{children}</ul>
    </section>
  );
}

/** Dashed lines in the right gutter joining providers on one backbone, across levels. */
function Lanes({ lanes, rows, hidden }: { lanes: Lane[]; rows: RefObject<Map<string, HTMLElement>>; hidden: boolean }) {
  const ref = useRef<SVGSVGElement>(null);
  const [ys, setYs] = useState(new Map<string, number>());
  useLayoutEffect(() => {
    const svg = ref.current;
    if (!svg?.parentElement) return;
    const measure = () => {
      const top = svg.getBoundingClientRect().top;
      const next = new Map<string, number>();
      for (const [id, el] of rows.current) {
        const r = el.getBoundingClientRect();
        next.set(id, r.top - top + r.height / 2);
      }
      setYs(next);
    };
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(svg.parentElement);
    for (const el of rows.current.values()) observer.observe(el);
    return () => observer.disconnect();
  }, [lanes, rows]);

  if (lanes.length === 0) return null;
  const drawn = lanes
    .map((lane, k) => ({ color: lane.color, x: 10 + k * LANE, ys: lane.ids.flatMap((id) => ys.get(id) ?? []) }))
    .filter((lane) => lane.ys.length > 1);
  const line = { strokeWidth: 1.5, strokeDasharray: "2 3" };
  return (
    <svg
      ref={ref}
      aria-hidden
      className={cn(
        "pointer-events-none absolute top-0 right-0 h-full transition-opacity max-sm:hidden",
        hidden && "opacity-0",
      )}
      width={lanes.length * LANE + 4}
    >
      {drawn.map(({ color, x, ys }) =>
        ys.map((y) => <line key={`t${x}-${y}`} x1={0} x2={x} y1={y} y2={y} stroke={color} {...line} />),
      )}
      {drawn.map(({ color, x, ys }) => (
        <line key={`v${x}`} x1={x} x2={x} y1={Math.min(...ys)} y2={Math.max(...ys)} stroke={color} {...line} />
      ))}
      {drawn.map(({ color, x, ys }) =>
        ys.map((y) => (
          <circle key={`d${x}-${y}`} cx={x} cy={y} r={3.5} fill={color} stroke="var(--background)" strokeWidth={2} />
        )),
      )}
    </svg>
  );
}

function NewLevel() {
  const { t } = useTranslation();
  const { setNodeRef, isOver } = useDroppable({ id: "new" });
  return (
    <div
      ref={setNodeRef}
      className={cn(
        "mt-3 rounded-lg border border-dashed px-4 py-5 text-center transition-colors",
        isOver ? "border-primary text-primary bg-primary/5" : "text-muted-foreground",
      )}
    >
      {t("providers.level.drop_new")}
    </div>
  );
}

const connectionTones: Record<ConnectionStatus["state"], Tone> = {
  connected: "success",
  waiting: "muted",
  paused: "warning",
  failing: "destructive",
  login_rejected: "destructive",
};

const connectionLabels: Record<ConnectionStatus["state"], MessageKey> = {
  connected: "providers.connection.connected",
  waiting: "providers.connection.waiting",
  paused: "providers.connection.paused",
  failing: "providers.connection.failing",
  login_rejected: "providers.connection.login_rejected",
};

const connectionHints: Record<ConnectionStatus["state"], MessageKey> = {
  connected: "providers.connection_hint.connected",
  waiting: "providers.connection_hint.waiting",
  paused: "providers.connection_hint.paused",
  failing: "providers.connection_hint.failing",
  login_rejected: "providers.connection_hint.login_rejected",
};

/** The status, and its meaning in an `InfoTip`, which opens on tap and focus too. */
function ConnectionState({ name, status, old }: { name: string; status: ConnectionStatus; old: boolean }) {
  const { t } = useTranslation();
  const tone = old ? "muted" : connectionTones[status.state];
  const label = t(connectionLabels[status.state]);
  const hint = t(connectionHints[status.state]);
  const left = old ? null : (status.open_for_ms ?? status.retry_in_ms);
  const wait = left != null ? ` · ${duration(Math.ceil(left / 1000))}` : "";
  return (
    <span className="inline-flex items-center gap-1.5 text-xs">
      <Status tone={tone}>{`${label}${wait}`}</Status>
      <InfoTip label={t("providers.connection.about", { name })}>{hint}</InfoTip>
    </span>
  );
}

/** Tries a login now instead of at the next automatic try; a refused one keeps waiting. */
function RetryLogin({ provider }: { provider: Provider }) {
  const { t } = useTranslation();
  const queryClient = useQueryClient();
  const retry = useMutation({
    mutationFn: () => body(api.POST("/api/v1/providers/{id}/retry", { params: { path: { id: provider.id } } })),
    onSettled: () => queryClient.invalidateQueries({ queryKey: STATUS }),
  });
  // The status line shows a refused login's reason; only a failed request needs its own.
  const failed = retry.isError ? retry.error.message : null;
  return (
    <div className="flex flex-wrap items-center gap-x-2 gap-y-1 pt-1">
      <Button size="xs" variant="outline" disabled={retry.isPending} onClick={() => retry.mutate()}>
        {retry.isPending ? <Loader2 className="animate-spin" /> : <RotateCcw />}
        {retry.isPending ? t("providers.retry_login.pending") : t("providers.retry_login.action")}
      </Button>
      {failed && (
        <span role="alert" lang="en" className="text-destructive text-xs">
          {failed}
        </span>
      )}
    </div>
  );
}

/**
 * What a stored speed covered, when it differs from the provider now: the connections that delivered data, those kept
 * for playback and the configured limit when they cover fewer than configured or the limit changed, another depth, the
 * download limit it ran under or ignored, and repeated test articles. An older record without counts says nothing.
 */
function SpeedDetails({ speed, provider }: { speed: Schemas["Speed"]; provider: Provider }) {
  const { t } = useTranslation();
  const connections = speedConnections(speed, provider.max_connections);
  const depth = speedDepth(speed, provider.pipeline_depth);
  const repeats = speed.repeats ?? 0;
  const reserved = connections?.reserved ?? 0;
  const parts = [
    connections && t("providers.row.speed_productive", { count: connections.productive }),
    reserved > 0 && t("providers.row.speed_reserved", { count: reserved }),
    connections && t("providers.row.speed_configured", { count: connections.configured }),
    depth != null && t("providers.row.speed_depth", { depth }),
    speed.limit_mb_per_s != null && t("providers.row.speed_limit", { rate: mbps(speed.limit_mb_per_s, 0) }),
    speed.ignore_download_limit === true && t("providers.row.speed_limit_ignored"),
    repeats > 0 && t("providers.row.speed_repeats", { count: repeats }),
  ].filter(Boolean);
  // Separate details, joined as everywhere else (DESIGN.md › Copywriting).
  return parts.length > 0 ? ` · ${parts.join(" · ")}` : null;
}

function Row({
  provider,
  backbone,
  color,
  twin,
  rows,
  speed,
  usage,
  status,
  old,
  disabled,
  saving,
  children,
}: {
  provider: Provider;
  backbone: string | undefined;
  color: string | undefined;
  /** An enabled provider on a level above with the same backbone. */
  twin: string | undefined;
  rows: RefObject<Map<string, HTMLElement>>;
  speed: Schemas["Speed"] | undefined;
  usage: Usage | undefined;
  /** Absent for disabled providers. */
  status: ConnectionStatus | undefined;
  /** `status` could not be renewed, so its countdown ran out and its dot is no live one. */
  old: boolean;
  /** Locked settings: no handle at all. */
  disabled: boolean;
  /** A save is pending: the handle stays (it may hold focus after a keyboard drop) but cannot drag, so no move saves on a stale revision. */
  saving: boolean;
  children: ReactNode;
}) {
  const { t } = useTranslation();
  const { attributes, listeners, setNodeRef, transform, isDragging } = useDraggable({ id: provider.id, disabled: disabled || saving });
  const track = useCallback(
    (el: HTMLElement | null) => {
      setNodeRef(el);
      if (el) rows.current.set(provider.id, el);
      else rows.current.delete(provider.id);
    },
    [setNodeRef, rows, provider.id],
  );
  return (
    <li
      ref={track}
      style={{ transform: CSS.Translate.toString(transform) }}
      className={cn(
        "flex flex-wrap items-center gap-x-3 gap-y-1 px-3 py-2.5",
        isDragging ? "bg-popover relative z-10 rounded-lg border shadow-lg" : "hover:bg-muted/40",
      )}
    >
      {!disabled && (
        // Closed while dragging, so the tip does not cover the row it moves with.
        <Tooltip open={isDragging ? false : undefined}>
          <TooltipTrigger asChild>
            <button
              type="button"
              className="text-muted-foreground hover:text-foreground -m-1.5 cursor-grab touch-none p-1.5 active:cursor-grabbing aria-disabled:cursor-default"
              aria-label={t("providers.row.move", { name: provider.name })}
              {...attributes}
              {...listeners}
            >
              <GripVertical className="size-4" />
            </button>
          </TooltipTrigger>
          <TooltipContent>{t("providers.row.drag")}</TooltipContent>
        </Tooltip>
      )}
      <div className={cn("min-w-0 flex-1", !provider.enabled && "opacity-60")}>
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
          {/* Badges wrap below a long name instead of squeezing it. */}
          <span className="max-w-full shrink-0 truncate font-medium" title={provider.name}>
            {provider.name}
          </span>
          {!provider.enabled && <Badge variant="outline">{t("common.disabled")}</Badge>}
          {backbone && (
            <Badge variant="secondary">
              {/* A bar like its lane, so it never reads as a status dot. */}
              {color && <span className="h-2.5 w-1 rounded-full" style={{ background: color }} />}
              {backbone}
            </Badge>
          )}
          {provider.enabled && status && <ConnectionState name={provider.name} status={status} old={old} />}
        </div>
        <div className="text-muted-foreground font-mono text-xs wrap-anywhere sm:truncate">
          {provider.username && `${provider.username}@`}
          {provider.hostname}:{provider.port}
        </div>
        <div className="text-muted-foreground text-xs sm:truncate">
          {t("providers.connections_depth", { count: provider.max_connections, depth: provider.pipeline_depth })}
          {provider.tls ? "" : ` · ${t("providers.row.no_tls")}`}
        </div>
        {speed && (
          <div className="text-muted-foreground text-xs">
            <span title={t("providers.row.speed_title", { when: ago(speed.at) })}>
              <Trans
                i18nKey={
                  speed.route === "socks5"
                    ? "providers.row.speed_socks5"
                    : speed.route
                      ? "providers.row.speed_direct"
                      : "providers.row.speed"
                }
                values={{ rate: mbps(speed.mb_per_s), when: ago(speed.at) }}
                components={{ rate: <span className="text-foreground tabular-nums" /> }}
              />
            </span>
            <SpeedDetails speed={speed} provider={provider} />
          </div>
        )}
        {twin && (
          <div className="text-muted-foreground text-xs">
            {t("providers.row.twin", { name: twin })}
          </div>
        )}
        {provider.enabled && (status?.state === "failing" || status?.state === "login_rejected") && (
          <>
            {status.error && (
              <div lang="en" className="text-destructive text-xs">
                {status.error}
              </div>
            )}
            <RetryLogin provider={provider} />
          </>
        )}
        {usage && <UsageLine usage={usage} />}
      </div>
      <div className="ml-auto flex shrink-0 gap-2 self-start max-sm:[&_button]:size-9">{children}</div>
    </li>
  );
}
