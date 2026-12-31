import { useMutation, useQuery, useQueryClient, type UseQueryResult } from "@tanstack/react-query";
import { useEffect, useId, useState } from "react";
import type { TFunction } from "i18next";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { CircleAlert, Loader2, RefreshCw, TriangleAlert } from "lucide-react";
import { toast } from "sonner";
import { cn } from "@/lib/utils";
import { api, body, type Schemas } from "./api/client";
import { ago, day, num } from "./format";
import type { MessageKey } from "./i18n";
import { ConfirmButton, Failure, NotRefreshed, ReadFailure } from "./ui";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";

type View = Schemas["LibraryView"];
type Strategy = Schemas["ImportStrategy"];
export type PreviewRequest = Partial<Schemas["PreviewRequest"]>;

const libraryKey = ["library"];

const busy = (v?: View) =>
  !!v && (v.state === "running" || v.state === "waiting" || v.preview_state === "running" || v.pending_remaps > 0);

export function useLibrary() {
  return useQuery({
    queryKey: libraryKey,
    queryFn: () => body(api.GET("/api/v1/library")),
    refetchInterval: (q) => (busy(q.state.data) ? 2000 : 30000),
  });
}

/** Counts started library actions, so only the newest one's view replaces the cache. */
let actionsStarted = 0;

function useAction(run: () => Promise<View>, done?: string) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: run,
    onMutate: () => ({ started: ++actionsStarted }),
    onSuccess: (view, _vars, context) => {
      // A view from an older action that answered late may predate a newer one: refetch instead.
      if (context.started === actionsStarted) client.setQueryData(libraryKey, view);
      else void client.invalidateQueries({ queryKey: libraryKey });
      void client.invalidateQueries({ queryKey: ["settings"] });
      if (done) toast.success(done);
    },
  });
}

/** The form a conversion goes to. A missing target reads as symlinks. */
const form = (s?: Strategy | null): Strategy => (s === "strm" ? "strm" : "symlinks");

/** What a preview asks for. Each kind has its own messages, because the form is not inserted into a sentence. */
export type PreviewKind = Strategy | "new_key" | "public_url" | "mount_dir" | "saved";

export function previewKind(req: PreviewRequest): PreviewKind {
  if (req.strategy) return form(req.strategy);
  if (req.new_key) return "new_key";
  if (req.public_url) return "public_url";
  if (req.mount_dir) return "mount_dir";
  return "saved";
}

const previewTitles: Record<PreviewKind, MessageKey> = {
  symlinks: "library.preview.title.symlinks",
  strm: "library.preview.title.strm",
  new_key: "library.preview.title.new_key",
  public_url: "library.preview.title.public_url",
  mount_dir: "library.preview.title.mount_dir",
  saved: "library.preview.title.saved",
};

const previewActions: Record<PreviewKind, MessageKey> = {
  symlinks: "library.preview.action.symlinks",
  strm: "library.preview.action.strm",
  new_key: "library.preview.action.new_key",
  public_url: "library.preview.action.public_url",
  mount_dir: "library.preview.action.mount_dir",
  saved: "library.preview.action.saved",
};

const bannerTitles: Record<Strategy, MessageKey> = {
  symlinks: "library.banner.converting.symlinks",
  strm: "library.banner.converting.strm",
};

const panelConverting: Record<Strategy, MessageKey> = {
  symlinks: "library.panel.converting.symlinks",
  strm: "library.panel.converting.strm",
};

const panelStopped: Record<Strategy, MessageKey> = {
  symlinks: "library.panel.stopped.symlinks",
  strm: "library.panel.stopped.strm",
};

function Bar({ done, total, labelledBy }: { done: number; total: number; labelledBy: string }) {
  const pct = total > 0 ? Math.min(100, (done / total) * 100) : 0;
  return (
    <div className="bg-muted h-1.5 w-full overflow-hidden rounded-full" role="progressbar" aria-labelledby={labelledBy} aria-valuenow={Math.round(pct)}>
      <div className="bg-primary h-full transition-[width]" style={{ width: `${pct}%` }} />
    </div>
  );
}

/** What a running conversion is doing, in one line. */
function Progress({ v }: { v: View }) {
  const { t } = useTranslation();
  const p = v.progress;
  if (v.state === "waiting") {
    return v.reason ? (
      <Trans i18nKey="library.progress.waiting" values={{ reason: v.reason }} components={{ server: <span lang="en" /> }} />
    ) : (
      t("library.progress.waiting_retry")
    );
  }
  if (p.phase === "rescanning") return t("library.progress.rescans", { done: p.rescans_done, total: p.rescans_total });
  if (p.phase === "walking" || p.total === 0) {
    return p.folder ? t("library.progress.reading", { folder: p.folder }) : t("library.progress.reading_folders");
  }
  return t("library.progress.files", { count: p.total, done: p.done });
}

/** On every page while the library is converting, stopped half-way, or not in the saved form. */
export function LibraryBanner() {
  const { t } = useTranslation();
  const v = useLibrary().data;
  if (!v) return null;
  const settings = (
    <Button asChild size="sm" variant="outline">
      <Link to="/settings/library">{t("library.banner.open_settings")}</Link>
    </Button>
  );
  if (v.state === "running" || v.state === "waiting") {
    return (
      <Alert className="mb-6">
        {v.state === "waiting" ? <TriangleAlert className="text-warning-text" /> : <Loader2 className="animate-spin" />}
        <AlertTitle>{t(bannerTitles[form(v.target)])}</AlertTitle>
        <AlertDescription>
          <p>
            <Trans i18nKey="library.banner.progress" components={{ step: <Progress v={v} /> }} />
          </p>
          {settings}
        </AlertDescription>
      </Alert>
    );
  }
  if (v.state === "cancelled") {
    return (
      <Alert className="mb-6">
        <TriangleAlert className="text-warning-text" />
        <AlertTitle>{t("library.banner.stopped")}</AlertTitle>
        <AlertDescription>
          <p>
            {v.progress.phase === "rescanning"
              ? t("library.banner.stopped_rescans", { count: v.progress.rescans_total - v.progress.rescans_done })
              : t("library.banner.stopped_mixed")}
          </p>
          {settings}
        </AlertDescription>
      </Alert>
    );
  }
  if (!v.form_current) {
    return (
      <Alert className="mb-6">
        <TriangleAlert className="text-warning-text" />
        <AlertTitle>{t("library.banner.not_current")}</AlertTitle>
        <AlertDescription>
          <p>{t("library.not_current")}</p>
          {settings}
        </AlertDescription>
      </Alert>
    );
  }
  return null;
}

/**
 * Previews `request` against the library folders, then saves it and converts the
 * library once confirmed. Closing it changes nothing.
 */
export function PreviewDialog({ request, onClose }: { request: PreviewRequest | null; onClose: () => void }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const library = useLibrary();
  const [accepted, setAccepted] = useState(false);
  const start = useAction(
    () =>
      body(
        api.POST("/api/v1/library/preview", {
          body: { strategy: null, public_url: null, mount_dir: null, new_key: false, ...request },
        }),
      ),
  );
  const confirm = useAction(() => body(api.POST("/api/v1/library/confirm")), t("library.toast.started"));
  const { mutate } = start;
  useEffect(() => {
    if (request) {
      setAccepted(false);
      mutate();
    }
  }, [request, mutate]);
  const close = () => {
    void api.DELETE("/api/v1/library/preview").then(() => client.invalidateQueries({ queryKey: libraryKey }));
    onClose();
  };
  const v = library.data;
  const p = v?.preview_state === "ready" && !start.isPending ? v.preview : null;
  const failing = p?.folders.filter((f) => !f.ok) ?? [];
  const blocked = !p || start.isError || (failing.length > 0 && !accepted);

  return (
    <Dialog open={!!request} onOpenChange={(open) => !open && close()}>
      <DialogContent className="sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>{request ? t(previewTitles[previewKind(request)]) : ""}</DialogTitle>
          <DialogDescription>
            {!request?.new_key && !request?.public_url && !request?.mount_dir
              ? t("library.preview.description_conversion")
              : t("library.preview.description")}
          </DialogDescription>
        </DialogHeader>
        <NotRefreshed query={library} modal />
        {start.isError ? (
          <Alert variant="destructive">
            <CircleAlert />
            <AlertDescription lang="en">{start.error.message}</AlertDescription>
          </Alert>
        ) : !p ? (
          <p className="text-muted-foreground flex items-center gap-2">
            <Loader2 className="size-4 animate-spin" /> {t("library.preview.reading")}
          </p>
        ) : (
          <div className="space-y-4">
            <ul className="space-y-1">
              {p.convert > 0 && <li>{t("library.preview.convert", { count: p.convert })}</li>}
              {p.rewrite > 0 && <li>{t("library.preview.rewrite", { count: p.rewrite })}</li>}
              {p.copy > 0 && <li>{t("library.preview.copy", { count: p.copy })}</li>}
              {p.strm_dir_rewrite > 0 && <li>{t("library.preview.strm_dir_rewrite", { count: p.strm_dir_rewrite })}</li>}
              {p.convert + p.rewrite + p.copy + p.strm_dir_rewrite === 0 && <li>{t("library.preview.nothing")}</li>}
              {p.dangling > 0 && <li className="text-muted-foreground">{t("library.preview.dangling", { count: p.dangling })}</li>}
              {p.arrs.map((a) => (
                <li key={a.name} className="text-muted-foreground">
                  {t("library.preview.arr_rescans", { count: a.files, arr: a.name })}
                </li>
              ))}
            </ul>
            {p.folders.length > 0 && (
              <div className="divide-y rounded-md border">
                {p.folders.map((f) => (
                  <div key={f.path} className="space-y-0.5 px-3 py-2">
                    <div className="flex items-center justify-between gap-2">
                      <span className="truncate font-mono text-xs">
                        {f.path}
                        {f.arr_path !== f.path && <span className="text-muted-foreground"> → {f.arr_path}</span>}
                      </span>
                      <span className={cn("shrink-0 text-xs", f.ok ? "text-muted-foreground" : "text-destructive")}>
                        {f.ok ? t("library.preview.folder_changes", { count: f.convert + f.rewrite }) : t("library.preview.left_out")}
                      </span>
                    </div>
                    {f.reason && (
                      <p lang="en" className="text-destructive text-xs">
                        {f.reason}
                      </p>
                    )}
                    <p className="text-muted-foreground text-xs">
                      {f.arr_roots.length > 0
                        ? t("library.preview.arr_roots", { roots: f.arr_roots.join(", ") })
                        : t("library.preview.no_arr_root")}
                    </p>
                  </div>
                ))}
              </div>
            )}
            {p.skipped_total > 0 && (
              <details className="text-xs">
                <summary className="cursor-pointer">{t("library.preview.skipped", { count: p.skipped_total })}</summary>
                <ul className="mt-1 max-h-40 space-y-0.5 overflow-auto font-mono">
                  {p.skipped.map((s) => (
                    <li key={s.path}>
                      {s.path}{" "}
                      <span lang="en" className="text-muted-foreground font-sans">
                        ({s.reason})
                      </span>
                    </li>
                  ))}
                </ul>
              </details>
            )}
            {p.warnings.length > 0 && (
              <Alert>
                <TriangleAlert className="text-warning-text" />
                <AlertDescription>
                  <ul className="list-disc space-y-0.5 pl-4">
                    {p.warnings.map((w) => (
                      <li key={w} lang="en">
                        {w}
                      </li>
                    ))}
                  </ul>
                </AlertDescription>
              </Alert>
            )}
            {failing.length > 0 && (
              <label className="flex items-center gap-2">
                <Checkbox checked={accepted} onCheckedChange={(v) => setAccepted(v === true)} />
                {t("library.preview.accept_left_out", { count: failing.length })}
              </label>
            )}
          </div>
        )}
        {confirm.isError && <Failure error={confirm.error} />}
        <DialogFooter>
          <Button variant="outline" onClick={close}>
            {t("common.cancel")}
          </Button>
          <Button disabled={blocked || confirm.isPending} onClick={() => confirm.mutate(undefined, { onSuccess: onClose })}>
            {confirm.isPending && <Loader2 className="animate-spin" />}
            {request && t(previewActions[previewKind(request)])}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function Details({ library, open, onOpenChange }: { library: UseQueryResult<View>; open: boolean; onOpenChange: (open: boolean) => void }) {
  const { t } = useTranslation();
  const v = library.data;
  if (!v) return null;
  const p = v.progress;
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>{t("library.details.title")}</DialogTitle>
          <DialogDescription>{p.folder ? t("library.details.now_in", { folder: p.folder }) : t("library.details.last_run")}</DialogDescription>
        </DialogHeader>
        <NotRefreshed query={library} modal />
        <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1">
          <dt className="text-muted-foreground">{t("library.details.converted")}</dt>
          <dd className="tabular-nums">{num(p.converted)}</dd>
          <dt className="text-muted-foreground">{t("library.details.rewritten")}</dt>
          <dd className="tabular-nums">{num(p.rewritten)}</dd>
          <dt className="text-muted-foreground">{t("library.details.copied")}</dt>
          <dd className="tabular-nums">{num(p.copied)}</dd>
          <dt className="text-muted-foreground">{t("library.details.rescans")}</dt>
          <dd className="tabular-nums">
            {t("library.details.rescans_value", { done: p.rescans_done, total: p.rescans_total })}
          </dd>
          <dt className="text-muted-foreground">{t("library.details.waiting")}</dt>
          <dd className="tabular-nums">{num(v.pending_remaps)}</dd>
          <dt className="text-muted-foreground">{t("library.details.dangling")}</dt>
          <dd className="tabular-nums">{num(p.dangling)}</dd>
        </dl>
        {p.problems_total > 0 && (
          <div>
            <p className="mb-1 font-medium">{t("library.not_converted", { count: p.problems_total })}</p>
            <ul className="bg-muted/50 max-h-60 space-y-1 overflow-auto rounded-md border p-2 text-xs">
              {p.problems.map((x) => (
                <li key={x.path}>
                  <span className="font-mono">{x.path}</span>
                  <span lang="en" className="text-muted-foreground block">
                    {x.reason}
                  </span>
                </li>
              ))}
            </ul>
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}

type Compat = Schemas["LegacyView"];

/** Uses, rewrites and when imported symlinks stop, for their row. */
function pathsDetail(t: TFunction, c: Compat): string {
  if (c.last_used_ms) {
    return c.retires_ms
      ? t("library.imported.paths.used_stops_on", { count: c.uses, rewritten: c.rewritten, last: ago(c.last_used_ms), day: day(c.retires_ms) })
      : t("library.imported.paths.used", { count: c.uses, rewritten: c.rewritten, last: ago(c.last_used_ms) });
  }
  return c.retires_ms
    ? t("library.imported.paths.stops_on", { count: c.uses, rewritten: c.rewritten, day: day(c.retires_ms) })
    : t("library.imported.paths.plain", { count: c.uses, rewritten: c.rewritten });
}

/** Uses, rewrites and when imported STRM links stop, for their row. */
function strmDetail(t: TFunction, c: Compat): string {
  if (c.last_used_ms) {
    return c.retires_ms
      ? t("library.imported.strm.used_stops_on", { count: c.uses, rewritten: c.rewritten, last: ago(c.last_used_ms), day: day(c.retires_ms) })
      : t("library.imported.strm.used", { count: c.uses, rewritten: c.rewritten, last: ago(c.last_used_ms) });
  }
  return c.retires_ms
    ? t("library.imported.strm.stops_on", { count: c.uses, rewritten: c.rewritten, day: day(c.retires_ms) })
    : t("library.imported.strm.plain", { count: c.uses, rewritten: c.rewritten });
}

/** Conversion progress and the keys still accepted, below the strategy cards. */
export function LibraryPanel({ onPreview }: { onPreview: (req: PreviewRequest) => void }) {
  const { t } = useTranslation();
  const library = useLibrary();
  const v = library.data;
  const [details, setDetails] = useState(false);
  const importedId = useId();
  const progressId = useId();
  const cancel = useAction(() => body(api.POST("/api/v1/library/cancel")), t("library.toast.stopping"));
  const check = useAction(() => body(api.POST("/api/v1/library/check")), t("library.toast.checking"));
  const revoke = useAction(() => body(api.POST("/api/v1/library/keys/revoke")), t("library.toast.revoked"));
  const stop = useAction(() => body(api.POST("/api/v1/library/legacy/stop")), t("library.toast.legacy_stopped"));
  const stopAltmountPaths = useAction(
    () => body(api.POST("/api/v1/library/altmount/paths/stop")),
    t("library.toast.altmount_paths_stopped"),
  );
  const stopDecypharrPaths = useAction(
    () => body(api.POST("/api/v1/library/decypharr/paths/stop")),
    t("library.toast.decypharr_paths_stopped"),
  );
  const stopDecypharrStrm = useAction(
    () => body(api.POST("/api/v1/library/decypharr/strm/stop")),
    t("library.toast.decypharr_strm_stopped"),
  );
  const stopAltmountStrm = useAction(
    () => body(api.POST("/api/v1/library/altmount/strm/stop")),
    t("library.toast.altmount_strm_stopped"),
  );
  if (!v) return <ReadFailure query={library} />;
  // One row per imported source that is still accepted; an install may have imported from both.
  const imported = [
    v.decypharr_paths && {
      id: "decypharr_paths",
      title: t("library.imported.title.decypharr_paths"),
      detail: pathsDetail(t, v.decypharr_paths),
      stop: stopDecypharrPaths,
      label: t("library.imported_paths.stop_label"),
      stopTitle: t("library.imported_paths.stop_title", { source: "Decypharr" }),
      stopMessage: t("library.imported_paths.stop_decypharr"),
      confirm: t("library.imported_paths.stop_confirm"),
    },
    v.decypharr_strm && {
      id: "decypharr_strm",
      title: t("library.imported.title.decypharr_strm"),
      detail: strmDetail(t, v.decypharr_strm),
      stop: stopDecypharrStrm,
      label: t("library.imported_strm.stop_label"),
      stopTitle: t("library.imported_strm.stop_title", { source: "Decypharr" }),
      stopMessage: t("library.imported.stop_strm", { source: "Decypharr" }),
      confirm: t("library.imported_strm.stop_confirm"),
    },
    v.altmount_paths && {
      id: "altmount_paths",
      title: t("library.imported.title.altmount_paths"),
      detail: pathsDetail(t, v.altmount_paths),
      stop: stopAltmountPaths,
      label: t("library.imported_paths.stop_label"),
      stopTitle: t("library.imported_paths.stop_title", { source: "altmount" }),
      stopMessage: t("library.imported.stop_altmount_paths"),
      confirm: t("library.imported_paths.stop_confirm"),
    },
    v.altmount_strm && {
      id: "altmount_strm",
      title: t("library.imported.title.altmount_strm"),
      detail: strmDetail(t, v.altmount_strm),
      stop: stopAltmountStrm,
      label: t("library.imported_strm.stop_label"),
      stopTitle: t("library.imported_strm.stop_title", { source: "altmount" }),
      stopMessage: t("library.imported.stop_strm", { source: "altmount" }),
      confirm: t("library.imported_strm.stop_confirm"),
    },
  ].filter((row) => !!row);
  // The newest failure shows, so an earlier failed action does not hide a later one.
  const failed = [cancel, check, revoke, stop, stopAltmountPaths, stopDecypharrPaths, stopAltmountStrm, stopDecypharrStrm]
    .filter((a) => a.isError)
    .sort((a, b) => b.submittedAt - a.submittedAt)[0]?.error;
  const active = v.state === "running" || v.state === "waiting";
  const p = v.progress;
  const key = v.previous_keys.at(-1);
  return (
    <div className="space-y-3">
      <NotRefreshed query={library} />
      {!v.form_current && !active && v.state !== "cancelled" && (
        <Alert>
          <TriangleAlert className="text-warning-text" />
          <AlertDescription>
            <span>{t("library.not_current")}</span>
            <Button type="button" size="sm" variant="outline" className="mt-2" onClick={() => onPreview({})}>
              {t("library.panel.preview")}
            </Button>
          </AlertDescription>
        </Alert>
      )}
      {(active || v.state === "cancelled") && (
        <div className="space-y-2 rounded-lg border p-3">
          <span id={progressId} className="font-medium">
            {t(v.state === "cancelled" ? panelStopped[form(v.target)] : panelConverting[form(v.target)])}
          </span>
          <Bar labelledBy={progressId} done={p.phase === "rescanning" ? p.rescans_done : p.done} total={p.phase === "rescanning" ? p.rescans_total : p.total} />
          <p className="text-muted-foreground text-xs">
            <Progress v={v} />
          </p>
          <div className="flex flex-wrap gap-2">
            {active ? (
              <Button type="button" size="sm" variant="outline" disabled={cancel.isPending} onClick={() => cancel.mutate()}>
                {t("common.cancel")}
              </Button>
            ) : (
              <Button type="button" size="sm" variant="outline" disabled={check.isPending} onClick={() => check.mutate()}>
                {t("library.panel.resume")}
              </Button>
            )}
            <Button type="button" size="sm" variant="ghost" onClick={() => setDetails(true)}>
              {t("library.panel.details")}
            </Button>
          </div>
        </div>
      )}
      {!active && v.state !== "cancelled" && (
        <div className="flex flex-wrap items-center gap-2 text-xs">
          <Button type="button" size="sm" variant="outline" disabled={check.isPending} onClick={() => check.mutate()}>
            <RefreshCw /> {t("library.panel.check")}
          </Button>
          {(p.problems_total > 0 || v.pending_remaps > 0) && (
            <Button type="button" size="sm" variant="ghost" onClick={() => setDetails(true)}>
              {p.problems_total > 0 && t("library.not_converted", { count: p.problems_total })}
              {p.problems_total > 0 && v.pending_remaps > 0 && " · "}
              {v.pending_remaps > 0 && t("library.panel.waiting_rescan", { count: v.pending_remaps })}
            </Button>
          )}
          <span className="text-muted-foreground">{t("library.panel.check_hint")}</span>
        </div>
      )}
      {key && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border px-3 py-2 text-xs">
          <span>
            {key.last_used_ms
              ? key.retires_ms
                ? t("library.key.used_retires", { used: ago(key.last_used_ms), retires: ago(key.retires_ms) })
                : t("library.key.used", { used: ago(key.last_used_ms) })
              : key.retires_ms
                ? t("library.key.unused_retires", { retires: ago(key.retires_ms) })
                : t("library.key.unused")}
          </span>
          <ConfirmButton
            variant="outline"
            label={t("library.key.revoke_label")}
            title={t("library.key.revoke_title")}
            message={t("library.key.revoke_message")}
            confirm={t("library.key.revoke_confirm")}
            onConfirm={() => revoke.mutate()}
          />
        </div>
      )}
      {/* Nothing to act on until a 1.x link is seen or rewritten; it retires on its own. */}
      {v.legacy && (v.legacy.uses > 0 || v.legacy.rewritten > 0) && (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border px-3 py-2 text-xs">
          <span>
            {v.legacy.last_used_ms
              ? v.legacy.retires_ms
                ? t("library.legacy.used_stops_on", {
                    count: v.legacy.uses,
                    last: ago(v.legacy.last_used_ms),
                    rewritten: v.legacy.rewritten,
                    day: day(v.legacy.retires_ms),
                  })
                : t("library.legacy.used", { count: v.legacy.uses, last: ago(v.legacy.last_used_ms), rewritten: v.legacy.rewritten })
              : v.legacy.retires_ms
                ? t("library.legacy.stops_on", { count: v.legacy.uses, rewritten: v.legacy.rewritten, day: day(v.legacy.retires_ms) })
                : t("library.legacy.plain", { count: v.legacy.uses, rewritten: v.legacy.rewritten })}
          </span>
          <ConfirmButton
            variant="outline"
            label={t("library.legacy.stop_label")}
            title={t("library.legacy.stop_title")}
            message={t("library.legacy.stop_message")}
            confirm={t("library.legacy.stop_confirm")}
            onConfirm={() => stop.mutate()}
          />
        </div>
      )}
      {imported.length > 0 && (
        <section aria-labelledby={importedId} className="space-y-2 pt-3">
          <h3 id={importedId} className="text-muted-foreground text-xs font-medium tracking-wide uppercase">
            {t("library.imported.heading")}
          </h3>
          <p className="text-muted-foreground text-xs text-pretty">{t("library.imported.description")}</p>
          <ul className="bg-card divide-y rounded-lg border">
            {imported.map((row) => (
              <li key={row.id} className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 px-3 py-2">
                <div className="min-w-0 flex-1 basis-64 space-y-0.5">
                  <p className="font-medium">{row.title}</p>
                  <p className="text-muted-foreground text-xs text-pretty tabular-nums">{row.detail}</p>
                </div>
                <ConfirmButton
                  variant="outline"
                  disabled={row.stop.isPending}
                  label={
                    <>
                      {row.stop.isPending && <Loader2 className="animate-spin" />}
                      {row.label}
                    </>
                  }
                  title={row.stopTitle}
                  message={row.stopMessage}
                  confirm={row.confirm}
                  onConfirm={() => row.stop.mutate()}
                />
              </li>
            ))}
          </ul>
          {(v.altmount_paths || v.altmount_strm) && (
            <p className="text-muted-foreground text-xs text-pretty">{t("library.altmount_reminder")}</p>
          )}
        </section>
      )}
      {failed && <Failure error={failed} />}
      <Details library={library} open={details} onOpenChange={setDetails} />
    </div>
  );
}
