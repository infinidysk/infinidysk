import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type ReactNode, type SetStateAction, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Link } from "react-router";
import { CircleAlert, Loader2, Search, Stethoscope, Trash2, TriangleAlert, Wrench } from "lucide-react";
import { toast } from "sonner";
import { api, body, HttpError, type Schemas } from "../api/client";
import { ago, stamp } from "../format";
import { useSettings } from "../settings";
import { Par2Jobs } from "../par2";
import { cn } from "@/lib/utils";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import {
  CheckStatus,
  checkResults,
  ConfirmDialog,
  Failure,
  healthStates,
  healthTones,
  InfoTip,
  Loading,
  PAGE,
  PageCheckbox,
  PageHeader,
  Pager,
  pageWithin,
  Panel,
  ReleaseName,
  RowActions,
  SelectionBar,
  Status,
  TextConfirmDialog,
} from "../ui";

/** `/content/<category>/…/<name>` → name and category. */
function parts(path: string) {
  return { name: path.slice(path.lastIndexOf("/") + 1), category: path.split("/")[2] };
}

/** The file's name, linked to it in the explorer when `id` is set, over its category. */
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
        <div className="truncate" title={name}>
          <ReleaseName name={name} />
        </div>
      )}
      {category && <div className="text-muted-foreground truncate text-xs">{category}</div>}
      {children}
    </TableCell>
  );
}

/** The only row of a three-column table with nothing in it yet, saying when rows will appear. */
function EmptyRow({ title, children }: { title: string; children: ReactNode }) {
  return (
    <TableRow className="hover:bg-transparent">
      <TableCell colSpan={3} className="py-6 text-center whitespace-normal">
        <p className="font-medium">{title}</p>
        <p className="text-muted-foreground mt-1">{children}</p>
      </TableCell>
    </TableRow>
  );
}

const stateHints: Record<Schemas["ItemHealth"], string> = {
  unchecked: "Imported, but not checked against your providers yet.",
  healthy: "The last check found every article it looked for.",
  degraded:
    "A few articles are missing, too few to stop playback: the file stays and plays, with a brief glitch where a gap is. It is not replaced automatically.",
  suspect: "A check found missing articles. A second check 15 minutes later confirms them before any repair starts.",
  repairing: "Missing articles are confirmed, and a replacement is being requested from the Arr that imported the file.",
  hidden: "An Arr is fetching a replacement. The file is hidden from the library until it arrives.",
  action_needed: "Automatic repair could not fix these files. They are listed under Needs action.",
  ignored: "Not a media file, so it is not checked.",
};

function Summary() {
  const { t } = useTranslation();
  const summary = useQuery({
    queryKey: ["health", "summary"],
    queryFn: () => body(api.GET("/api/v1/health/summary")),
  });
  if (!summary.data?.length) return null;
  return (
    <div className="mb-6 flex flex-wrap gap-x-6 gap-y-2">
      {summary.data.map(({ state, files }) => (
        <Status key={state} tone={healthTones[state]}>
          {t(healthStates[state])} <span className="text-muted-foreground tabular-nums">{files.toLocaleString()}</span>
          <InfoTip label={`About ${t(healthStates[state]).toLowerCase()}`}>{stateHints[state]}</InfoTip>
        </Status>
      ))}
    </div>
  );
}

/** Daily Arr reconciliations held for deleting too much at once. */
function Reconcile() {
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
      if (confirm) toast.success(`Deleted ${n} ${n === 1 ? "file" : "files"}`);
      void client.invalidateQueries({ queryKey: ["arr-reconcile"] });
      void client.invalidateQueries({ queryKey: ["files"] });
    },
  });
  const [deleting, setDeleting] = useState<Schemas["HeldReconcile"]>();
  if (!held.data?.length) return null;
  return (
    <section className="mb-6">
      <h2 className="mb-1 font-medium">Library cleanup on hold</h2>
      <p className="text-muted-foreground mb-3">
        These Arrs no longer list many files they imported from here. That is more than 5% of their files at once, so
        nothing was deleted. Confirm to delete the files the Arr still lacks, or keep them all.
      </p>
      {act.isError && <Failure error={act.error} className="mb-3" />}
      <div className="space-y-3">
        {held.data.map((run) => (
          <Panel key={`${run.instance}-${run.at_ms}`}>
            <div className="flex flex-wrap items-center justify-between gap-2 border-b px-4 py-3">
              <div>
                <div className="font-medium">
                  {run.name} lacks {run.files.length.toLocaleString()} of {run.owned.toLocaleString()}{" "}
                  {run.owned === 1 ? "file" : "files"}
                </div>
                <div className="text-muted-foreground text-xs" title={stamp(run.at_ms)}>
                  Found {ago(run.at_ms)}
                </div>
              </div>
              <div className="flex gap-2">
                <Button
                  variant="outline"
                  size="sm"
                  disabled={act.isPending}
                  onClick={() => act.mutate({ instance: run.instance, at: run.at_ms, confirm: false })}
                >
                  Keep all
                </Button>
                <Button variant="outline" size="sm" disabled={act.isPending} onClick={() => setDeleting(run)}>
                  Delete files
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
        title={`Delete ${deleting?.files.length.toLocaleString()} ${deleting?.files.length === 1 ? "file" : "files"}?`}
        message={`${deleting?.name} no longer lists these files. They leave the library and any library links to them break. This cannot be undone.`}
        expected={String(deleting?.files.length ?? "")}
        confirm="Delete files"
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

const files = (n: number) => `${n.toLocaleString()} ${n === 1 ? "file" : "files"}`;

/** What an action did, before a count of files: "Removed 3 files". */
const verb: Record<Action, string> = {
  check: "Re-check requested for",
  repair: "Replacement requested for",
  remove: "Removed",
};

/**
 * What may have happened to the files a request without an answer left, and what trying again does with them. A
 * removed file is gone, so a retry skips it. A re-checked or replaced file may already be back in this list, and a
 * retry acts on it again.
 */
const mayBeDone: Record<Action, string> = {
  check: "re-checked. Trying again skips the ones that no longer need action, and re-checks again any that came back here",
  repair:
    "sent for a replacement. Trying again skips the ones that no longer need action, and asks again for any that came back here",
  remove: "removed. Trying again skips those",
};

/** What did not happen to the files a failed request left, for one file and for several. */
const notDone: Record<Action, [string, string]> = {
  check: ["was not re-checked", "were not re-checked"],
  repair: ["got no replacement request", "got no replacement request"],
  remove: ["was not removed", "were not removed"],
};

const skipReason = (reason: Schemas["SkipReason"], n: number) =>
  reason === "left_state"
    ? n === 1
      ? "it no longer needs action"
      : "they no longer need action"
    : n === 1
      ? "it is no longer in the library"
      : "they are no longer in the library";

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
 * load; the text then says what happens either way.
 */
function confirmation(
  action: Action,
  n: number,
  autoRepair: boolean | undefined,
  deletesUnowned: boolean | undefined,
  removesDeadLinks: boolean | undefined,
) {
  const one = n === 1;
  const unowned =
    deletesUnowned === undefined
      ? one
        ? " If no Arr imported this file and Health settings delete such files, it is deleted."
        : " Files that no Arr imported are deleted if Health settings say so."
      : deletesUnowned
        ? one
          ? " If no Arr imported this file, it is deleted, as set in Health settings."
          : " Files that no Arr imported are deleted, as set in Health settings."
        : "";
  const links =
    removesDeadLinks === undefined
      ? " If the Remove dead links job is scheduled, it can remove those links later; otherwise they stay until you run it."
      : removesDeadLinks
        ? " The Remove dead links job can remove those links later. It may wait for your review, and it asks an Arr to search only for monitored media."
        : " Remove dead links is not scheduled, so the links stay until you run it.";
  switch (action) {
    case "check":
      return {
        title: one ? "Re-check this file?" : `Re-check ${files(n)}?`,
        message:
          autoRepair === false
            ? "Automatic repair is off, so a file that is still broken comes back here."
            : `A file that is still broken goes through automatic repair again${autoRepair ? "" : ", if it is on"}.${unowned}`,
        confirm: one ? "Re-check file" : "Re-check files",
      };
    case "repair":
      return {
        title: one ? "Try another replacement for this file?" : `Try another replacement for ${files(n)}?`,
        // Confirming only queues the attempt: automatic repair decides, and may give up before it asks an Arr.
        message: `${
          one
            ? "This queues a replacement attempt. If the file's Arr starts a replacement, the file is hidden while it waits. If automatic repair cannot replace it, for example after repeated replacements brought no working copy, it comes back here."
            : "This queues a replacement attempt for each file. A file whose Arr starts a replacement is hidden while it waits. A file automatic repair cannot replace, for example after repeated replacements brought no working copy, comes back here."
        }${autoRepair ? "" : ` This needs automatic repair to be on; with it off, ${one ? "the file comes" : "the files come"} back here.`}${unowned}`,
        confirm: "Try another replacement",
      };
    case "remove":
      return {
        title: one ? "Remove this file?" : `Remove ${files(n)}?`,
        message: `Library links that point to ${one ? "this file" : "these files"} stop working.${links} This cannot be undone.`,
        confirm: one ? "Remove file" : "Remove files",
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
  const skipped = result.skipped
    .filter((skip) => skip.files > 0)
    .map((skip) => `${skip.files.toLocaleString()} skipped: ${skipReason(skip.reason, skip.files)}.`);
  if (result.error && result.unknown) {
    return (
      <Alert variant="destructive" className="mb-3">
        <CircleAlert />
        <AlertDescription className="break-words">
          {verb[action]} {result.applied.toLocaleString()} of {files(requested)}, then a request failed: {result.error}.
          Some of the {files(result.unfinished.length)} it did not finish may have been {mayBeDone[action]}.{" "}
          {kept && `${result.unfinished.length === 1 ? "It was" : "They were"} selected again. `}
          {skipped.join(" ")}
        </AlertDescription>
      </Alert>
    );
  }
  if (result.error) {
    const one = result.unfinished.length === 1;
    return (
      <Alert variant="destructive" className="mb-3">
        <CircleAlert />
        <AlertDescription className="break-words">
          {verb[action]} {result.applied.toLocaleString()} of {files(requested)}. {result.unfinished.length.toLocaleString()}{" "}
          {notDone[action][one ? 0 : 1]}: {result.error}.{" "}
          {kept ? `${one ? "It was" : "They were"} selected again.` : "You changed the selection meanwhile, so it stays as you left it."}{" "}
          {skipped.join(" ")}
        </AlertDescription>
      </Alert>
    );
  }
  return (
    <p role="status" className="text-muted-foreground mb-3">
      {verb[action]} {files(result.applied)}. {skipped.join(" ")}
    </p>
  );
}

function Attention() {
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
      if (!result.error && result.applied > 0) toast.success(`${verb[action]} ${files(result.applied)}`);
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
      toast.error(`Could not select every file: ${errorText(error)}`);
    } finally {
      setSelectingAll(false);
    }
  };
  // The list has nothing to say until it has files, so it shows no loading state. A failure it does show, with the
  // last result and the selection, which stay until the next action even when no page could be read.
  if (!data && !list.isError) return null;
  // A failed refresh can keep an earlier empty answer; its error still shows.
  if (data && total === 0 && inProgress === 0 && !outcome && selected.size === 0 && !list.isError) return null;
  const page = data?.files ?? [];
  const ids = page.map((file) => file.item_id);
  const chosen = [...selected];
  const busy = act.isPending;
  const pending = (action: Action) => busy && act.variables.action === action;
  // After Previous or Next, the old page's rows stay on screen until the new page arrives. They are not the page the
  // pager names, so nothing selects them or acts on them meanwhile.
  const stale = list.isPlaceholderData;
  const dialog = asking && confirmation(asking.action, asking.ids.length, autoRepair, deletesUnowned, removesDeadLinks);
  const closeDialog = (open: boolean) => !open && setAsking(undefined);
  const confirmAsked = () => asking && act.mutate(asking);
  return (
    <section className="mb-6">
      <h2 className="mb-1 font-medium">
        Needs action{" "}
        {data && <span className="text-muted-foreground tabular-nums">{total.toLocaleString()}</span>}
      </h2>
      <p className="text-muted-foreground mb-3">
        Automatic repair gave up on these files.{" "}
        {autoRepair !== false ? (
          "Re-check starts the check and repair again. Try another replacement queues a request to the Arr for a different release."
        ) : (
          <>
            <Link to="/settings/health" className="text-foreground underline underline-offset-4">
              Automatic repair
            </Link>{" "}
            is off, so Re-check only checks the files again and replacements are not offered.
          </>
        )}{" "}
        Remove deletes the file.{deletesUnowned && " A file that no Arr imported is deleted when it is still broken."}
      </p>
      {list.isError && <Failure error={list.error} className="mb-3" />}
      {inProgress > 0 && (
        <p className="text-muted-foreground mb-3 tabular-nums">
          {inProgress === 1 ? "1 file is" : `${inProgress.toLocaleString()} files are`} waiting for a re-check or a
          replacement.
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
              {files(total)} ·{" "}
              {stale ? `loading page ${Math.floor(offset / PAGE) + 1}` : `showing ${offset + 1}–${offset + page.length}`}
            </span>
          }
        >
          <Button variant="outline" size="sm" disabled={!selected.size || busy} onClick={() => start("check", chosen)}>
            {pending("check") ? <Loader2 className="animate-spin" /> : <Stethoscope />}
            Re-check
          </Button>
          {autoRepair !== false ? (
            <Button variant="outline" size="sm" disabled={!selected.size || busy} onClick={() => start("repair", chosen)}>
              {pending("repair") ? <Loader2 className="animate-spin" /> : <Wrench />}
              Try another replacement
            </Button>
          ) : (
            <Tooltip>
              <TooltipTrigger asChild>
                <Button variant="outline" size="sm" aria-disabled="true" className="aria-disabled:opacity-50">
                  <Wrench />
                  Try another replacement
                </Button>
              </TooltipTrigger>
              <TooltipContent className="max-w-xs text-pretty">
                Automatic repair is off, so replacements are not offered.
              </TooltipContent>
            </Tooltip>
          )}
          <Button variant="outline" size="sm" disabled={!selected.size || busy} onClick={() => start("remove", chosen)}>
            {pending("remove") ? <Loader2 className="animate-spin" /> : <Trash2 />}
            Remove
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
                    label="Select every file on this page"
                    disabled={stale}
                  />
                </TableHead>
                <TableHead>Item</TableHead>
                <TableHead className="hidden w-32 sm:table-cell">Added</TableHead>
                <TableHead className="w-20">
                  <span className="sr-only">Actions</span>
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {page.map((file) => {
                const id = file.item_id;
                // Once the check that gave up is pruned, the newest check says something else: label it.
                const why = file.reason ?? (file.latest?.message && `Last check: ${file.latest.message}`);
                return (
                  <TableRow key={id} data-state={selected.has(id) ? "selected" : undefined}>
                    <TableCell className="w-8">
                      <Checkbox
                        aria-label={`Select ${file.name}`}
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
                          {file.requested.action === "check" ? "Re-check requested" : "Replacement requested"}{" "}
                          {ago(file.requested.at)}
                        </div>
                      )}
                      {why && <div className="text-muted-foreground text-xs whitespace-normal">{why}</div>}
                    </Item>
                    <TableCell className="text-muted-foreground hidden sm:table-cell" title={stamp(file.added)}>
                      {ago(file.added)}
                    </TableCell>
                    <TableCell>
                      <RowActions
                        name={file.name}
                        actions={[
                          { label: "Re-check health", icon: <Stethoscope />, disabled: busy || stale, onSelect: () => start("check", [id]) },
                          autoRepair !== false && {
                            label: "Try another replacement",
                            icon: <Wrench />,
                            disabled: busy || stale,
                            onSelect: () => start("repair", [id]),
                          },
                          { label: "Remove", icon: <Trash2 />, destructive: true, disabled: busy || stale, onSelect: () => start("remove", [id]) },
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

/** Releases health asked an Arr to replace; matching NZBs fail to import until each expires. */
function Rejected() {
  const [limit, setLimit] = useState(REJECTED_ROWS);
  const rejected = useQuery({
    queryKey: ["health", "rejected"],
    queryFn: () => body(api.GET("/api/v1/health/rejected")),
  });
  if (!rejected.data?.length) return null;
  return (
    <section className="mb-6">
      <h2 className="mb-1 font-medium">Rejected releases</h2>
      <p className="text-muted-foreground mb-3">
        Health asked an Arr to replace these. An NZB with the same name or the same articles fails to import until the
        block expires, so the Arr picks a different release.
      </p>
      <Panel>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Release</TableHead>
              <TableHead className="hidden w-32 sm:table-cell">Rejected</TableHead>
              <TableHead className="w-32">Expires</TableHead>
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
            {Math.min(limit, rejected.data.length)} of {rejected.data.length}
          </span>
          {limit > REJECTED_ROWS && (
            <Button variant="ghost" size="sm" onClick={() => setLimit(REJECTED_ROWS)}>
              Show fewer
            </Button>
          )}
          {limit < rejected.data.length && (
            <Button variant="outline" size="sm" onClick={() => setLimit((n) => n + REJECTED_ROWS)}>
              Show more
            </Button>
          )}
        </div>
      )}
    </section>
  );
}

/** Routine checks are off: only rechecks, playback reports and repairs run. */
function Disabled() {
  const settings = useSettings();
  const view = settings.data;
  if (!view || view.settings.health.enabled) return null;
  const locked = view.locked.some((l) => l === "health" || l === "health.enabled");
  return (
    <Alert className="mb-6">
      <TriangleAlert className="text-warning-text" />
      <AlertTitle>Routine health checks are off</AlertTitle>
      <AlertDescription>
        Files are not checked on a schedule. New files stay unchecked and are not analyzed, unless the import sample size is
        100%: then each import is a file’s first check. Re-checks you start and problems found during playback are
        still handled.{" "}
        {locked && (
          <>
            The <code className="font-mono text-xs">INFINIDYSK__HEALTH__ENABLED</code> environment variable turns them off;
            remove it to turn them on.{" "}
          </>
        )}
        <Link to="/settings/health" className="text-foreground relative underline underline-offset-4 after:absolute after:-inset-y-1 after:inset-x-0">
          {locked ? "Open health settings" : "Turn them on in Settings"}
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
  return (
    <section className="mb-6">
      <h2 className="mb-3 font-medium">Schedule</h2>
      {schedule.isPending ? (
        <Loading />
      ) : schedule.isError ? (
        <Failure error={schedule.error} />
      ) : (
        <Panel>
          <Table>
            <TableHeader className={cn(schedule.data.length === 0 && "opacity-50")}>
              <TableRow>
                <TableHead>Item</TableHead>
                <TableHead className="w-32">State</TableHead>
                <TableHead className="hidden w-32 sm:table-cell">Due</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {schedule.data.length === 0 && (
                <EmptyRow title="Nothing scheduled">Files due for a check or a repair show up here.</EmptyRow>
              )}
              {schedule.data.map((s) => (
                <TableRow key={s.item_id}>
                  <Item name={s.name} category={s.category} id={s.item_id} />
                  <TableCell>
                    <Status tone={healthTones[s.state]}>{t(healthStates[s.state])}</Status>
                    <div className="text-muted-foreground mt-0.5 text-xs sm:hidden">
                      {s.due && s.due > Date.now() ? ago(s.due) : "Now"}
                    </div>
                  </TableCell>
                  <TableCell className="text-muted-foreground hidden sm:table-cell" title={s.due ? stamp(s.due) : undefined}>
                    {s.due && s.due > Date.now() ? ago(s.due) : "Now"}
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
  const query = { limit: PAGE + 1, offset, search: term || undefined, result: result === "any" ? undefined : result };
  const health = useQuery({
    queryKey: ["health", query],
    queryFn: () => body(api.GET("/api/v1/health", { params: { query } })),
    placeholderData: keepPreviousData,
  });

  return (
    <>
      <PageHeader title="Health" description="Article checks against your providers from the last 30 days" />
      <Disabled />
      <Summary />
      <Reconcile />
      <Attention />
      <Schedule />
      <Par2Jobs />
      <Rejected />
      <h2 className="mb-3 font-medium">History</h2>
      <div className="mb-3 flex flex-wrap items-center gap-2">
        <div className="relative min-w-40 flex-1 sm:max-w-80">
          <Search className="text-muted-foreground pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2" aria-hidden />
          <Input
            className="pl-8"
            placeholder="Search file names"
            aria-label="Search file names"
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
          <SelectTrigger className="w-44" aria-label="Result">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            <SelectItem value="any">Any result</SelectItem>
            {Object.entries(checkResults).map(([value, label]) => (
              <SelectItem key={value} value={value}>
                {t(label)}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      {health.isPending ? (
        <Loading />
      ) : health.isError ? (
        <Failure error={health.error} />
      ) : (
        <>
          <Panel>
            <Table>
              <TableHeader className={cn(health.data.length === 0 && "opacity-50")}>
                <TableRow>
                  <TableHead>Item</TableHead>
                  <TableHead className="w-48">Result</TableHead>
                  <TableHead className="hidden w-32 sm:table-cell">Checked</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {health.data.length === 0 &&
                  (filtered ? (
                    <EmptyRow title="No results found">
                      {term ? <>No checks match “{term}” with this result.</> : "No checks have this result."}
                    </EmptyRow>
                  ) : (
                    <EmptyRow title="No health checks yet">
                      {enabled
                        ? "Imported files are checked against your providers over time. Results from the last 30 days show up here."
                        : "Routine checks are off, so only re-checks you start and problems found during playback show up here."}
                    </EmptyRow>
                  ))}
                {health.data.slice(0, PAGE).map((check) => (
                  <TableRow key={`${check.item_id}-${check.created_at}`}>
                    <Item {...parts(check.path)} id={check.in_library ? check.item_id : undefined}>
                      {check.message && <div className="text-muted-foreground truncate text-xs">{check.message}</div>}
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
  );
}
