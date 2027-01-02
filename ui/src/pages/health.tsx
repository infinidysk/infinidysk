import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type ReactNode, type SetStateAction, useEffect, useRef, useState } from "react";
import type { TFunction } from "i18next";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { CircleAlert, Loader2, Search, Stethoscope, Trash2, TriangleAlert, Wrench } from "lucide-react";
import { toast } from "sonner";
import { api, body, HttpError, type Schemas } from "../api/client";
import { ago, num, stamp } from "../format";
import type { MessageKey } from "../i18n";
import { useDebridOnly, useUsesTorrents } from "../debrid-accounts";
import { useSettings } from "../settings";
import { HostedFiles } from "./hosted-health";
import { KeptFiles } from "./kept-files";
import { Par2Jobs } from "../par2";
import { cn } from "@/lib/utils";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import {
  checkResults,
  CheckStatus,
  ConfirmDialog,
  Failure,
  healthStates,
  healthTones,
  InfoTip,
  Loading,
  NotRefreshed,
  PAGE,
  PageCheckbox,
  PageHeader,
  Pager,
  pageWithin,
  Panel,
  ReadFailure,
  ReleaseName,
  RowActions,
  SelectionBar,
  Status,
  TextConfirmDialog,
  useReadFailed,
} from "../ui";

/** `/content/<category>/…/<name>` → name and category. */
function parts(path: string) {
  return { name: path.slice(path.lastIndexOf("/") + 1), category: path.split("/")[2] };
}

/**
 * The file's name, linked to it in the explorer when `id` is set, over its category.
 * Without a link the name is the only place to read it, so it wraps instead of truncating: a `title` needs a hover.
 */
function Item({ name, category, id, children }: { name: string; category?: string | null; id?: string; children?: ReactNode }) {
  return (
    <TableCell className="w-full max-w-0">
      {id ? (
        <Link
          to={`/explorer?${new URLSearchParams({ item: id, search: name })}`}
          className="block truncate hover:underline"
          title={name}
        >
          <ReleaseName name={name} />
        </Link>
      ) : (
        <div className="break-words whitespace-normal">
          <ReleaseName name={name} />
        </div>
      )}
      {category && <div className="text-muted-foreground truncate text-xs">{category}</div>}
      {children}
    </TableCell>
  );
}

/**
 * The only row of a three-column table with nothing in it yet, saying when rows will appear. The message spans the two
 * columns phones show; a cell spanning all three would bring back the third column there (a `table-fixed` table counts
 * it), so that cell keeps its breakpoint like the column head.
 */
function EmptyRow({ title, children }: { title: string; children: ReactNode }) {
  return (
    <TableRow className="hover:bg-transparent">
      <TableCell colSpan={2} className="py-6 text-center whitespace-normal">
        <p className="font-medium">{title}</p>
        <p className="text-muted-foreground mt-1">{children}</p>
      </TableCell>
      <TableCell className="hidden sm:table-cell" />
    </TableRow>
  );
}

const stateHints: Record<Schemas["ItemHealth"], MessageKey> = {
  unchecked: "health.hint.unchecked",
  healthy: "health.hint.healthy",
  degraded: "health.hint.degraded",
  suspect: "health.hint.suspect",
  repairing: "health.hint.repairing",
  hidden: "health.hint.hidden",
  action_needed: "health.hint.action_needed",
  ignored: "health.hint.ignored",
};

/** The accessible name of each state's info button: "About degraded". */
const stateAbout: Record<Schemas["ItemHealth"], MessageKey> = {
  unchecked: "health.about.unchecked",
  healthy: "health.about.healthy",
  degraded: "health.about.degraded",
  suspect: "health.about.suspect",
  repairing: "health.about.repairing",
  hidden: "health.about.hidden",
  action_needed: "health.about.action_needed",
  ignored: "health.about.ignored",
};

function Summary() {
  const { t } = useTranslation();
  const summary = useQuery({
    queryKey: ["health", "summary"],
    queryFn: () => body(api.GET("/api/v1/health/summary")),
  });
  // `Disabled`, right above, has nothing to say without them.
  const settings = useSettings();
  if (!summary.isFetched) return <Loading />;
  return (
    <>
      <ReadFailure query={[settings, summary]} className="mb-6" />
      {!!summary.data?.length && (
        <div className="mb-6 flex flex-wrap gap-x-6 gap-y-2">
          {summary.data.map(({ state, files }) => (
            <Status key={state} tone={healthTones[state]}>
              {t(healthStates[state])} <span className="text-muted-foreground tabular-nums">{num(files)}</span>
              <InfoTip label={t(stateAbout[state])}>{t(stateHints[state])}</InfoTip>
            </Status>
          ))}
        </div>
      )}
    </>
  );
}

/** Daily Arr reconciliations held for deleting too much at once. */
function Reconcile() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const held = useQuery({
    queryKey: ["arr-reconcile"],
    queryFn: () => body(api.GET("/api/v1/arr/reconcile")),
  });
  const act = useMutation({
    mutationFn: ({ instance, at, confirm }: { instance: string; at: number; confirm: boolean }) => {
      const path = { instance, at };
      return confirm
        ? body(api.POST("/api/v1/arr/reconcile/{instance}/{at}/confirm", { params: { path } }))
        : body(api.DELETE("/api/v1/arr/reconcile/{instance}/{at}", { params: { path } }));
    },
    onSuccess: (result, { confirm }) => {
      const n = result?.deleted ?? 0;
      if (confirm) toast.success(t("health.reconcile.deleted", { count: n }));
      void client.invalidateQueries({ queryKey: ["arr-reconcile"] });
      void client.invalidateQueries({ queryKey: ["files"] });
    },
  });
  const [deleting, setDeleting] = useState<Schemas["HeldReconcile"]>();
  const failed = useReadFailed(held);
  if (!held.isFetched) return <Loading />;
  if (!held.data?.length)
    return (
      failed && (
        <section className="mb-6">
          <h2 className="mb-3 font-medium">{t("health.reconcile.title")}</h2>
          <ReadFailure query={held} />
        </section>
      )
    );
  return (
    <section className="mb-6">
      <h2 className="mb-1 font-medium">{t("health.reconcile.title")}</h2>
      <p className="text-muted-foreground mb-3">{t("health.reconcile.why")}</p>
      <NotRefreshed query={held} className="mb-3" />
      {act.isError && <Failure error={act.error} className="mb-3" />}
      <div className="space-y-3">
        {held.data.map((run) => (
          <Panel key={`${run.instance}-${run.at_ms}`}>
            <div className="flex flex-wrap items-center justify-between gap-2 border-b px-4 py-3">
              <div>
                <div className="font-medium">
                  {t("health.reconcile.lacks", { arr: run.name, missing: run.files.length, count: run.owned })}
                </div>
                <div className="text-muted-foreground text-xs" title={stamp(run.at_ms)}>
                  {t("health.reconcile.found", { time: ago(run.at_ms) })}
                </div>
              </div>
              <div className="flex gap-2">
                <Button
                  variant="outline"
                  size="sm"
                  disabled={act.isPending}
                  onClick={() => act.mutate({ instance: run.instance, at: run.at_ms, confirm: false })}
                >
                  {t("health.reconcile.keep_all")}
                </Button>
                <Button variant="outline" size="sm" disabled={act.isPending} onClick={() => setDeleting(run)}>
                  {t("health.reconcile.delete")}
                </Button>
              </div>
            </div>
            <ul className="max-h-48 overflow-y-auto px-4 py-2 text-xs">
              {run.files.map((f) => (
                <li key={`${f.item}-${f.path}`} className="text-muted-foreground truncate py-0.5" title={f.path}>
                  {f.path}
                </li>
              ))}
            </ul>
          </Panel>
        ))}
      </div>
      <TextConfirmDialog
        open={!!deleting}
        onOpenChange={(open) => !open && setDeleting(undefined)}
        title={t("health.reconcile.confirm_title", { count: deleting?.files.length ?? 0 })}
        message={t("health.reconcile.confirm_message", { arr: deleting?.name })}
        expected={String(deleting?.files.length ?? "")}
        confirm={t("health.reconcile.delete")}
        onConfirm={() => deleting && act.mutate({ instance: deleting.instance, at: deleting.at_ms, confirm: true })}
      />
    </section>
  );
}

type Action = Schemas["ActionNeededAction"];
/** What a run did. `unknown`: a request got no answer, so the server may have handled some of the unfinished ids. */
type ActionResult = Schemas["ActionNeededResult"] & { unknown?: boolean };

/** The most ids one request may carry; a larger selection is sent in batches, in order. */
const BATCH = 1000;

/** The line under the list after a run that finished: "Removed 3 files." */
const doneLine: Record<Action, MessageKey> = {
  check: "health.outcome.check.done",
  repair: "health.outcome.repair.done",
  remove: "health.outcome.remove.done",
};

/** The toast after a run that finished: "Removed 3 files". */
const doneToast: Record<Action, MessageKey> = {
  check: "health.outcome.check.toast",
  repair: "health.outcome.repair.toast",
  remove: "health.outcome.remove.toast",
};

/** What a run did before a failed request: "Removed 2 of 5 files." */
const partly: Record<Action, MessageKey> = {
  check: "health.outcome.check.partly",
  repair: "health.outcome.repair.partly",
  remove: "health.outcome.remove.partly",
};

/**
 * What may have happened to the files a request without an answer left, and what trying again does with them. A
 * removed file is gone, so a retry skips it. A re-checked or replaced file may already be back in this list, and a
 * retry acts on it again.
 */
const mayBeDone: Record<Action, MessageKey> = {
  check: "health.outcome.check.may_be_done",
  repair: "health.outcome.repair.may_be_done",
  remove: "health.outcome.remove.may_be_done",
};

/** The server's error inside an outcome sentence, marked as English. */
const errorTag = { error: <span lang="en" /> };

/** What a run did before a request got no answer: "Removed 2 of 5 files, then a request failed: <error>." */
function PartlyUnknown({ action, requested, applied, error }: { action: Action; requested: number; applied: number; error: string }) {
  const values = { applied, error };
  switch (action) {
    case "check":
      return <Trans i18nKey="health.outcome.check.partly_unknown" count={requested} values={values} components={errorTag} />;
    case "repair":
      return <Trans i18nKey="health.outcome.repair.partly_unknown" count={requested} values={values} components={errorTag} />;
    case "remove":
      return <Trans i18nKey="health.outcome.remove.partly_unknown" count={requested} values={values} components={errorTag} />;
  }
}

/** What did not happen to the files a failed request left: "3 were not removed: <error>." */
function NotDone({ action, left, error }: { action: Action; left: number; error: string }) {
  switch (action) {
    case "check":
      return <Trans i18nKey="health.outcome.check.not_done" count={left} values={{ error }} components={errorTag} />;
    case "repair":
      return <Trans i18nKey="health.outcome.repair.not_done" count={left} values={{ error }} components={errorTag} />;
    case "remove":
      return <Trans i18nKey="health.outcome.remove.not_done" count={left} values={{ error }} components={errorTag} />;
  }
}

/** "3 skipped: they are no longer in the library." */
const skipped: Record<Schemas["SkipReason"], MessageKey> = {
  left_state: "health.outcome.skipped.left_state",
  not_found: "health.outcome.skipped.not_found",
};

const errorText = (error: unknown) => (error instanceof Error ? error.message : String(error));

/**
 * Sends `ids` a batch at a time. A failed batch stops the run; its ids and every later id come back unfinished. A 4xx
 * answer means the server rejected the batch before touching a file. Any other failure, such as a lost answer or a
 * gateway error, may have followed some writes, so its run comes back `unknown`.
 */
async function actOn(action: Action, ids: string[]): Promise<ActionResult> {
  const all: ActionResult = { applied: 0, skipped: [], unfinished: [], error: null };
  for (let at = 0; at < ids.length; at += BATCH) {
    let result: ActionResult;
    try {
      result = await body(api.POST("/api/v1/health/action-needed", { body: { action, ids: ids.slice(at, at + BATCH) } }));
    } catch (error) {
      const rejected = error instanceof HttpError && error.status >= 400 && error.status < 500;
      return { ...all, unfinished: ids.slice(at), error: errorText(error), unknown: !rejected };
    }
    all.applied += result.applied;
    for (const skip of result.skipped) {
      const same = all.skipped.find((s) => s.reason === skip.reason);
      if (same) same.files += skip.files;
      else all.skipped.push({ ...skip });
    }
    if (result.error) return { ...all, unfinished: [...result.unfinished, ...ids.slice(at + BATCH)], error: result.error };
  }
  return all;
}

/** Every id in the list, for "Select all". One answer: reading pages would miss a file when another leaves between them. */
const allIds = async () => (await body(api.GET("/api/v1/health/action-needed/ids"))).ids;

/**
 * The confirmation for `action` on `n` files. A setting is `undefined` while the settings are loading or failed to
 * load; the text then says what happens either way. A message is whole sentences joined by spaces.
 */
function confirmation(
  t: TFunction,
  action: Action,
  n: number,
  autoRepair: boolean | undefined,
  deletesUnowned: boolean | undefined,
  removesDeadLinks: boolean | undefined,
) {
  // "This file" names exactly one file, which is not a plural form: in some languages `_one` also covers 21.
  const one = n === 1;
  const count = { count: n };
  const unowned =
    deletesUnowned === undefined
      ? one
        ? t("health.confirm.unowned_maybe_single")
        : t("health.confirm.unowned_maybe_many")
      : deletesUnowned
        ? one
          ? t("health.confirm.unowned_deleted_single")
          : t("health.confirm.unowned_deleted_many")
        : null;
  const links =
    removesDeadLinks === undefined
      ? t("health.confirm.links_maybe")
      : removesDeadLinks
        ? t("health.confirm.links_scheduled")
        : t("health.confirm.links_unscheduled");
  const sentences = (...parts: (string | null | false)[]) => parts.filter(Boolean).join(" ");
  switch (action) {
    case "check":
      return {
        title: one ? t("health.confirm.check.title_single") : t("health.confirm.check.title", count),
        message:
          autoRepair === false
            ? t("health.confirm.check.repair_off")
            : sentences(autoRepair ? t("health.confirm.check.repair_on") : t("health.confirm.check.repair_maybe"), unowned),
        confirm: one ? t("health.confirm.check.confirm_single") : t("health.confirm.check.confirm_many"),
      };
    case "repair":
      return {
        title: one ? t("health.confirm.repair.title_single") : t("health.confirm.repair.title", count),
        // Confirming only queues the attempt: automatic repair decides, and may give up before it asks an Arr.
        message: sentences(
          one ? t("health.confirm.repair.message_single") : t("health.confirm.repair.message_many"),
          !autoRepair && (one ? t("health.confirm.repair.needs_repair_single") : t("health.confirm.repair.needs_repair_many")),
          unowned,
        ),
        confirm: t("health.confirm.repair.confirm"),
      };
    case "remove":
      return {
        title: one ? t("health.confirm.remove.title_single") : t("health.confirm.remove.title", count),
        message: sentences(
          one ? t("health.confirm.remove.message_single") : t("health.confirm.remove.message_many"),
          links,
          t("health.confirm.cannot_undo"),
        ),
        confirm: one ? t("health.confirm.remove.confirm_single") : t("health.confirm.remove.confirm_many"),
      };
  }
}

/** What the last action did; it stays until the next action, also when the list is empty. */
/**
 * `kept`: the files a failure left were selected again; not when the user changed the selection meanwhile. The line
 * says so in the past tense, because it stays while the user changes the selection afterwards.
 */
function Outcome({
  action,
  requested,
  result,
  kept,
}: {
  action: Action;
  requested: number;
  result: ActionResult;
  kept: boolean;
}) {
  const { t } = useTranslation();
  const lines = result.skipped
    .filter((skip) => skip.files > 0)
    .map((skip) => t(skipped[skip.reason], { count: skip.files }))
    .join(" ");
  const left = result.unfinished.length;
  if (result.error && result.unknown) {
    return (
      <Alert variant="destructive" className="mb-3">
        <CircleAlert />
        <AlertDescription className="break-words">
          <PartlyUnknown action={action} requested={requested} applied={result.applied} error={result.error} />{" "}
          {t(mayBeDone[action], { count: left })} {kept && `${left === 1 ? t("health.outcome.kept_single") : t("health.outcome.kept_many")} `}
          {lines}
        </AlertDescription>
      </Alert>
    );
  }
  if (result.error) {
    return (
      <Alert variant="destructive" className="mb-3">
        <CircleAlert />
        <AlertDescription className="break-words">
          {t(partly[action], { count: requested, applied: result.applied })}{" "}
          <NotDone action={action} left={left} error={result.error} />{" "}
          {kept
            ? left === 1
              ? t("health.outcome.kept_single")
              : t("health.outcome.kept_many")
            : t("health.outcome.selection_changed")} {lines}
        </AlertDescription>
      </Alert>
    );
  }
  return (
    <p role="status" className="text-muted-foreground mb-3">
      {t(doneLine[action], { count: result.applied })} {lines}
    </p>
  );
}

function Attention() {
  const { t } = useTranslation();
  const client = useQueryClient();
  // Each is `undefined` until the settings load, and stays so if they fail: no action guesses the policy.
  const settings = useSettings().data?.settings;
  const autoRepair = settings?.health.auto_repair;
  const deletesUnowned = settings && settings.health.auto_repair && settings.health.unowned_action === "delete";
  const removesDeadLinks = settings?.maintenance.scheduled.includes("remove-dead-links");
  const [offset, setOffset] = useState(0);
  const [selected, setSelectedState] = useState<Set<string>>(() => new Set());
  const [selectingAll, setSelectingAll] = useState(false);
  /** Counts selection changes, so a Select all that finishes after a later change or action is dropped. */
  const selection = useRef(0);
  const setSelected = (next: SetStateAction<Set<string>>) => {
    selection.current += 1;
    setSelectedState(next);
  };
  const [asking, setAsking] = useState<{ action: Action; ids: string[] }>();
  const [outcome, setOutcome] = useState<{ action: Action; requested: number; result: ActionResult; kept: boolean }>();
  const query = { limit: PAGE, offset };
  const list = useQuery({
    queryKey: ["health", "action-needed", query],
    queryFn: () => body(api.GET("/api/v1/health/action-needed", { params: { query } })),
    placeholderData: keepPreviousData,
  });
  const data = list.data;
  const failed = useReadFailed(list);
  const total = data?.total ?? 0;
  const inProgress = data?.in_progress ?? 0;
  // Handled files leave the list; once a page empties, show the one before it. Only a settled response
  // clamps: a cached or placeholder page can carry an older total than the list has now.
  const settled = !list.isFetching;
  useEffect(() => {
    if (data && settled) setOffset((current) => pageWithin(current, data.total));
  }, [data, settled]);
  const act = useMutation({
    mutationFn: ({ action, ids }: { action: Action; ids: string[] }) => actOn(action, ids),
    onMutate: () => {
      // The action owns the selection now; a Select all still reading ids would bring handled files back.
      selection.current += 1;
      setOutcome(undefined);
      return { started: selection.current };
    },
    onSuccess: (result, { action, ids }, context) => {
      // Handled and skipped files leave the selection. The ones a failure left are selected again for a retry, unless
      // the user changed the selection while the action ran: their edit wins, so a file they cleared stays cleared.
      const kept = selection.current === context.started;
      setOutcome({ action, requested: ids.length, result, kept });
      const left = new Set(result.unfinished);
      setSelected((current) => {
        const next = new Set(current);
        for (const id of ids) if (!left.has(id)) next.delete(id);
        if (kept) for (const id of left) next.add(id);
        return next;
      });
      // A failure is reported by the alert, which also counts what was applied.
      if (!result.error && result.applied > 0) toast.success(t(doneToast[action], { count: result.applied }));
    },
    onSettled: () => {
      void client.invalidateQueries({ queryKey: ["health"] });
      void client.invalidateQueries({ queryKey: ["files"] });
    },
  });
  /**
   * A single re-check runs at once only when the settings rule out a delete; every other action asks first and acts on
   * the ids it asked about.
   */
  const start = (action: Action, ids: string[]) =>
    action === "check" && ids.length === 1 && deletesUnowned === false
      ? act.mutate({ action, ids })
      : setAsking({ action, ids });
  const selectAll = async () => {
    setSelectingAll(true);
    const started = selection.current;
    try {
      const ids = await allIds();
      if (selection.current === started) setSelected(new Set(ids));
    } catch (error) {
      toast.error(<Trans i18nKey="health.attention.select_all_failed" values={{ error: errorText(error) }} components={errorTag} />);
    } finally {
      setSelectingAll(false);
    }
  };
  // Not on a later page, which is a new query with the rows of the last one.
  if (list.isPending && !list.isFetched) return <Loading />;
  // A failed list loads again.
  if (!data && !list.isError) return null;
  // A failure shows with the last result and the selection, which stay until the next action even when no page could be
  // read.
  // A failed refresh can keep an earlier empty answer; its error still shows.
  if (data && total === 0 && inProgress === 0 && !outcome && selected.size === 0 && !failed) return null;
  const page = data?.files ?? [];
  const ids = page.map((file) => file.item_id);
  const chosen = [...selected];
  const busy = act.isPending;
  const pending = (action: Action) => busy && act.variables.action === action;
  // After Previous or Next, the old page's rows stay on screen until the new page arrives. They are not the page the
  // pager names, so nothing selects them or acts on them meanwhile.
  const stale = list.isPlaceholderData;
  const dialog = asking && confirmation(t, asking.action, asking.ids.length, autoRepair, deletesUnowned, removesDeadLinks);
  const closeDialog = (open: boolean) => !open && setAsking(undefined);
  const confirmAsked = () => asking && act.mutate(asking);
  return (
    <section className="mb-6">
      <h2 className="mb-1 font-medium">
        {t("health.attention.title")}{" "}
        {data && <span className="text-muted-foreground tabular-nums">{num(total)}</span>}
      </h2>
      <p className="text-muted-foreground mb-3">
        {t("health.attention.gave_up")}{" "}
        {autoRepair !== false ? (
          t("health.attention.repair_on")
        ) : (
          <Trans
            i18nKey="health.attention.repair_disabled"
            components={{ settings_link: <Link to="/settings/health" className="text-foreground underline underline-offset-4" /> }}
          />
        )}{" "}
        {t("health.attention.remove")}
        {deletesUnowned && ` ${t("health.attention.unowned_deleted")}`}
      </p>
      <ReadFailure query={list} className="mb-3" />
      {inProgress > 0 && (
        <p className="text-muted-foreground mb-3 tabular-nums">
          {t("health.attention.in_progress", { count: inProgress })}
        </p>
      )}
      {outcome && <Outcome {...outcome} />}
      {/* Files a failed request left stay selected, so the toolbar stays while anything is selected. */}
      {(page.length > 0 || selected.size > 0) && (
        <SelectionBar
          selected={selected.size}
          total={total}
          pageSelected={ids.length > 0 && ids.every((id) => selected.has(id))}
          onSelectAll={() => void selectAll()}
          onClear={() => setSelected(new Set())}
          selectingAll={selectingAll}
          idle={
            <span>
              {stale
                ? t("health.attention.loading_page", { count: total, page: Math.floor(offset / PAGE) + 1 })
                : page.length >= total
                  ? t("health.attention.count", { count: total })
                  : t("health.attention.showing", { count: total, first: offset + 1, last: offset + page.length })}
            </span>
          }
        >
          <Button variant="outline" size="sm" disabled={!selected.size || busy} onClick={() => start("check", chosen)}>
            {pending("check") ? <Loader2 className="animate-spin" /> : <Stethoscope />}
            {t("health.attention.recheck")}
          </Button>
          {autoRepair !== false ? (
            <Button variant="outline" size="sm" disabled={!selected.size || busy} onClick={() => start("repair", chosen)}>
              {pending("repair") ? <Loader2 className="animate-spin" /> : <Wrench />}
              {t("health.attention.replace")}
            </Button>
          ) : (
            // A tooltip on the button would not open on tap; the info button opens on hover, focus and tap.
            <span className="inline-flex items-center gap-2">
              <Button variant="outline" size="sm" disabled>
                <Wrench />
                {t("health.attention.replace")}
              </Button>
              <InfoTip label={t("health.attention.replace_off_about")}>{t("health.attention.replace_off")}</InfoTip>
            </span>
          )}
          <Button variant="outline" size="sm" disabled={!selected.size || busy} onClick={() => start("remove", chosen)}>
            {pending("remove") ? <Loader2 className="animate-spin" /> : <Trash2 />}
            {t("health.attention.remove_button")}
          </Button>
        </SelectionBar>
      )}
      {page.length > 0 && (
        <Panel className={cn(list.isFetching && "opacity-80")}>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead className="w-8">
                  <PageCheckbox
                    ids={ids}
                    selected={selected}
                    onChange={setSelected}
                    label={t("health.attention.select_page")}
                    disabled={stale}
                  />
                </TableHead>
                <TableHead>{t("health.column.item")}</TableHead>
                <TableHead className="hidden w-32 sm:table-cell">{t("health.column.added")}</TableHead>
                <TableHead className="w-20">
                  <span className="sr-only">{t("common.actions")}</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {page.map((file) => {
                const id = file.item_id;
                // Once the check that gave up is pruned, the newest check says something else: label it.
                const last = file.latest?.message;
                return (
                  <TableRow key={id} data-state={selected.has(id) ? "selected" : undefined}>
                    <TableCell className="w-8">
                      <Checkbox
                        aria-label={t("health.attention.select_file", { name: file.name })}
                        checked={selected.has(id)}
                        disabled={stale}
                        onCheckedChange={(on) =>
                          setSelected((current) => {
                            const next = new Set(current);
                            if (on === true) next.add(id);
                            else next.delete(id);
                            return next;
                          })
                        }
                      />
                    </TableCell>
                    <Item name={file.name} category={file.category} id={id}>
                      {file.requested && (
                        <div className="text-muted-foreground text-xs whitespace-normal" title={stamp(file.requested.at)}>
                          {file.requested.action === "check"
                            ? t("health.attention.requested_check", { time: ago(file.requested.at) })
                            : t("health.attention.requested_replacement", { time: ago(file.requested.at) })}
                        </div>
                      )}
                      {file.reason != null ? (
                        file.reason && (
                          <div lang="en" className="text-muted-foreground text-xs whitespace-normal">
                            {file.reason}
                          </div>
                        )
                      ) : (
                        last && (
                          <div className="text-muted-foreground text-xs whitespace-normal">
                            <Trans
                              i18nKey="health.attention.last_check"
                              values={{ message: last }}
                              components={{ message: <span lang="en" /> }}
                            />
                          </div>
                        )
                      )}
                    </Item>
                    <TableCell className="text-muted-foreground hidden sm:table-cell" title={stamp(file.added)}>
                      {ago(file.added)}
                    </TableCell>
                    <TableCell>
                      <RowActions
                        name={file.name}
                        actions={[
                          { label: t("health.attention.recheck_health"), icon: <Stethoscope />, disabled: busy || stale, onSelect: () => start("check", [id]) },
                          autoRepair !== false && {
                            label: t("health.attention.replace"),
                            icon: <Wrench />,
                            disabled: busy || stale,
                            onSelect: () => start("repair", [id]),
                          },
                          { label: t("health.attention.remove_button"), icon: <Trash2 />, destructive: true, disabled: busy || stale, onSelect: () => start("remove", [id]) },
                        ]}
                      />
                    </TableCell>
                  </TableRow>
                );
              })}
            </TableBody>
          </Table>
        </Panel>
      )}
      {/* A page that failed to load keeps Previous, so the user can go back. */}
      {(page.length > 0 || offset > 0) && (
        <Pager offset={offset} more={offset + PAGE < total} onChange={setOffset} />
      )}
      {asking &&
        dialog &&
        (asking.action === "remove" && asking.ids.length > 1 ? (
          <TextConfirmDialog
            open
            onOpenChange={closeDialog}
            {...dialog}
            expected={String(asking.ids.length)}
            onConfirm={confirmAsked}
          />
        ) : (
          <ConfirmDialog
            open
            onOpenChange={closeDialog}
            {...dialog}
            // A re-check deletes nothing only when the settings rule deletion out.
            variant={asking.action === "check" && deletesUnowned === false ? "default" : "destructive"}
            onConfirm={confirmAsked}
          />
        ))}
    </section>
  );
}

const REJECTED_ROWS = 10;

/**
 * Releases health asked an Arr to replace. Until each expires, an NZB fails to import if a single
 * file's first article ID matches a remembered ID; other positions are not compared. An NZB
 * matching only a name imports with a 100% availability check, never during an inspection.
 */
function Rejected() {
  const { t } = useTranslation();
  const [limit, setLimit] = useState(REJECTED_ROWS);
  const rejected = useQuery({
    queryKey: ["health", "rejected"],
    queryFn: () => body(api.GET("/api/v1/health/rejected")),
  });
  const failed = useReadFailed(rejected);
  if (!rejected.isFetched) return <Loading />;
  if (!rejected.data?.length)
    return (
      failed && (
        <section className="mb-6">
          <h2 className="mb-3 font-medium">{t("health.rejected.title")}</h2>
          <ReadFailure query={rejected} />
        </section>
      )
    );
  return (
    <section className="mb-6">
      <h2 className="mb-1 font-medium">{t("health.rejected.title")}</h2>
      <p className="text-muted-foreground mb-3 text-pretty">{t("health.rejected.summary")}</p>
      <NotRefreshed query={rejected} className="mb-3" />
      <Panel>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>{t("health.rejected.release")}</TableHead>
              <TableHead className="hidden w-32 sm:table-cell">{t("health.rejected.rejected")}</TableHead>
              <TableHead className="w-32">{t("health.rejected.expires")}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {rejected.data.slice(0, limit).map((r) => (
              <TableRow key={`${r.name}-${r.rejected_at}`}>
                <Item name={r.name} />
                <TableCell className="text-muted-foreground hidden sm:table-cell" title={stamp(r.rejected_at)}>
                  {ago(r.rejected_at)}
                </TableCell>
                <TableCell className="text-muted-foreground" title={stamp(r.expires_at)}>
                  {ago(r.expires_at)}
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </Panel>
      {rejected.data.length > REJECTED_ROWS && (
        <div className="text-muted-foreground mt-3 flex items-center justify-end gap-2 text-xs">
          <span className="tabular-nums">
            {t("health.rejected.shown", { shown: Math.min(limit, rejected.data.length), total: rejected.data.length })}
          </span>
          {limit > REJECTED_ROWS && (
            <Button variant="ghost" size="sm" onClick={() => setLimit(REJECTED_ROWS)}>
              {t("common.show_fewer")}
            </Button>
          )}
          {limit < rejected.data.length && (
            <Button variant="outline" size="sm" onClick={() => setLimit((n) => n + REJECTED_ROWS)}>
              {t("common.show_more")}
            </Button>
          )}
        </div>
      )}
    </section>
  );
}

/** Routine checks are off: only rechecks, playback reports and repairs run. */
function Disabled() {
  const { t } = useTranslation();
  const settings = useSettings();
  const view = settings.data;
  if (!settings.isFetched) return <Loading />;
  if (!view || view.settings.health.enabled) return null;
  const locked = view.locked.some((l) => l === "health" || l === "health.enabled");
  return (
    <Alert className="mb-6">
      <TriangleAlert className="text-warning-text" />
      <AlertTitle>{t("health.disabled.title")}</AlertTitle>
      <AlertDescription>
        {t("health.disabled.description")}{" "}
        {locked && (
          <>
            <Trans
              i18nKey="health.disabled.locked"
              values={{ variable: "INFINIDYSK__HEALTH__ENABLED" }}
              components={{ code: <code className="font-mono text-xs" /> }}
            />{" "}
          </>
        )}
        <Link to="/settings/health" className="text-foreground relative underline underline-offset-4 after:absolute after:-inset-y-1 after:inset-x-0">
          {locked ? t("health.disabled.open_settings") : t("health.disabled.turn_on")}
        </Link>
      </AlertDescription>
    </Alert>
  );
}

function Schedule() {
  const { t } = useTranslation();
  const schedule = useQuery({
    queryKey: ["health", "schedule"],
    queryFn: () => body(api.GET("/api/v1/health/schedule")),
    refetchInterval: 60_000,
  });
  if (!schedule.isFetched) return <Loading />;
  return (
    <section className="mb-6">
      <h2 className="mb-3 font-medium">{t("health.schedule.title")}</h2>
      <NotRefreshed query={schedule} className="mb-3" />
      {schedule.isPending ? (
        <Loading />
      ) : !schedule.data ? (
        <Failure error={schedule.error} />
      ) : (
        <Panel>
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>{t("health.column.item")}</TableHead>
                <TableHead className="w-32">{t("health.schedule.state")}</TableHead>
                <TableHead className="hidden w-32 sm:table-cell">{t("health.schedule.due")}</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {schedule.data.length === 0 && (
                <EmptyRow title={t("health.schedule.empty_title")}>{t("health.schedule.empty")}</EmptyRow>
              )}
              {schedule.data.map((s) => (
                <TableRow key={s.item_id}>
                  <Item name={s.name} category={s.category} id={s.item_id} />
                  <TableCell>
                    <Status tone={healthTones[s.state]}>{t(healthStates[s.state])}</Status>
                    <div className="text-muted-foreground mt-0.5 text-xs sm:hidden">
                      {s.due && s.due > Date.now() ? ago(s.due) : t("health.schedule.now")}
                    </div>
                  </TableCell>
                  <TableCell className="text-muted-foreground hidden sm:table-cell" title={s.due ? stamp(s.due) : undefined}>
                    {s.due && s.due > Date.now() ? ago(s.due) : t("health.schedule.now")}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </Panel>
      )}
    </section>
  );
}

export function Health() {
  const { t } = useTranslation();
  const [offset, setOffset] = useState(0);
  const [search, setSearch] = useState("");
  const [result, setResult] = useState<"any" | Schemas["CheckResult"]>("any");
  const term = search.trim();
  const filtered = term !== "" || result !== "any";
  const enabled = useSettings().data?.settings.health.enabled ?? true;
  const debridOnly = useDebridOnly();
  const torrents = useUsesTorrents();
  const query = { limit: PAGE + 1, offset, search: term || undefined, result: result === "any" ? undefined : result };
  const health = useQuery({
    queryKey: ["health", query],
    queryFn: () => body(api.GET("/api/v1/health", { params: { query } })),
    placeholderData: keepPreviousData,
  });
  // Without Usenet nothing is on the schedule and nothing gets a check of its articles. Old checks still show.
  const usenet = !debridOnly || filtered || offset > 0 || !!health.data?.length;

  return (
    // No skeleton can match lists of any length, so what follows one stays hidden until its first answer. The page then
    // fills from the top, and nothing on it moves. A failure is an answer too: `isPending` is true again when a query
    // without data loads once more, so each list asks `isFetched`.
    <div className="[&>[aria-busy]~*]:hidden">
      <PageHeader
        title={t("health.title")}
        description={debridOnly ? t("health.description_hosted") : torrents ? t("health.description_both") : t("health.description")}
      />
      <Disabled />
      <Summary />
      <Reconcile />
      <Attention />
      <HostedFiles />
      <KeptFiles />
      {usenet && <Schedule />}
      <Par2Jobs />
      <Rejected />
      {usenet && (
        <>
          <h2 className="mb-3 font-medium">{t("health.history.title")}</h2>
          <div className="mb-3 flex flex-wrap items-center gap-2">
            <div className="relative min-w-40 flex-1 sm:max-w-80">
              <Search className="text-muted-foreground pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2" aria-hidden />
              <Input
                className="pl-8"
                placeholder={t("health.history.search")}
                aria-label={t("health.history.search")}
                value={search}
                onChange={(e) => {
                  setSearch(e.target.value);
                  setOffset(0);
                }}
              />
            </div>
            <Select
              value={result}
              onValueChange={(v) => {
                setResult(v as typeof result);
                setOffset(0);
              }}
            >
              <SelectTrigger className="w-44" aria-label={t("health.history.result")}>
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="any">{t("health.history.any_result")}</SelectItem>
                {Object.entries(checkResults).map(([value, label]) => (
                  <SelectItem key={value} value={value}>
                    {t(label)}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <NotRefreshed query={health} className="mb-3" />
          {health.isPending ? (
            <Loading />
          ) : !health.data ? (
            <Failure error={health.error} />
          ) : (
            <>
              <Panel>
                {/* Fixed, so a long result cannot take the file names' width; the result wraps instead. */}
                <Table className="table-fixed">
                  <TableHeader>
                    <TableRow>
                      <TableHead>{t("health.column.item")}</TableHead>
                      <TableHead className="w-36 sm:w-48">{t("health.history.result")}</TableHead>
                      <TableHead className="hidden w-32 sm:table-cell">{t("health.history.checked")}</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {health.data.length === 0 &&
                      (filtered ? (
                        <EmptyRow title={t("common.no_results")}>
                          {term ? t("health.history.no_match", { term }) : t("health.history.no_result")}
                        </EmptyRow>
                      ) : (
                        <EmptyRow title={t("health.history.empty_title")}>
                          {enabled ? t("health.history.empty") : t("health.history.empty_disabled")}
                        </EmptyRow>
                      ))}
                    {health.data.slice(0, PAGE).map((check) => (
                      <TableRow key={`${check.item_id}-${check.created_at}`}>
                        <Item {...parts(check.path)} id={check.in_library ? check.item_id : undefined}>
                          {check.message && (
                            <div lang="en" className="text-muted-foreground text-xs break-words whitespace-normal">
                              {check.message}
                            </div>
                          )}
                        </Item>
                        <TableCell>
                          <CheckStatus check={check} />
                          <div className="text-muted-foreground mt-0.5 text-xs sm:hidden">{ago(check.created_at)}</div>
                        </TableCell>
                        <TableCell className="text-muted-foreground hidden sm:table-cell" title={stamp(check.created_at)}>
                          {ago(check.created_at)}
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              </Panel>
              <Pager offset={offset} more={health.data.length > PAGE} onChange={setOffset} />
            </>
          )}
        </>
      )}
    </div>
  );
}
