import { type ReactNode, useEffect, useId, useRef, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { TFunction } from "i18next";
import { Trans, useTranslation } from "react-i18next";
import { CircleAlert, Download, Loader2, NotebookPen, Pin, PinOff, RotateCcw, ShieldCheck, Trash2, Upload } from "lucide-react";
import { api, body, type Schemas } from "./api/client";
import { ago, bytes, num, stamp } from "./format";
import type { MessageKey } from "./i18n";
import { useDatabase } from "./database";
import { JobCard, useMaintenance } from "./maintenance";
import { CleanupPaused, useCleanupPause } from "./par2";
import { BackupEstimate, useBucketEstimate } from "./pages/par2-bucket";
import { type Settings as Doc, waitForRestart } from "./settings";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Textarea } from "@/components/ui/textarea";
import { cn } from "@/lib/utils";
import {
  ConfirmButton,
  ConfirmDialog,
  Empty,
  Failure,
  Field,
  Loading,
  Locked,
  NotRefreshed,
  NumberInput,
  Panel,
  RowActions,
  SettingGroup,
  SettingsPanel,
  SettingsSection,
  Status,
  TextConfirmDialog,
  type Tone,
  useDiscardGuard,
} from "./ui";

type Backup = Schemas["BackupView"];
type Live = Schemas["LiveMaintenance"];

const kinds: Record<Schemas["BackupKind"], MessageKey> = {
  scheduled: "backups.kind.scheduled",
  manual: "backups.kind.manual",
  uploaded: "backups.kind.uploaded",
  added: "backups.kind.added",
};

const NOTE_MAX = 500;

/** A restore or undo the browser is waiting on, then the attempt it checks `last_restore` against. */
type Wait = { action: "restore" | "undo"; attempt: string; live?: Live | null };

const fileUrl = (name: string) => `/api/v1/backups/${encodeURIComponent(name)}/file`;

function useBackups(fast: boolean) {
  return useQuery({
    queryKey: ["backups"],
    queryFn: () => body(api.GET("/api/v1/backups")),
    refetchInterval: fast ? 2000 : 30_000,
  });
}

/**
 * The check state of a backup: its label and tone, the visible reason a check failed or a restore is unavailable,
 * and the full time of a passed check for the hover title.
 */
function check(t: TFunction, b: Backup): { label: string; tone: Tone; reason?: ReactNode; title?: string } {
  if (b.incomplete) return { label: t("backups.check.incomplete"), tone: "warning", reason: t("backups.check.incomplete_tip") };
  if (b.newer) return { label: t("backups.check.newer"), tone: "warning", reason: t("backups.check.newer_tip") };
  if (b.verify_error) {
    return {
      label: t("backups.check.failed"),
      tone: "destructive",
      reason: <Trans i18nKey="backups.check.failed_reason" values={{ reason: b.verify_error }} components={{ reason: <span lang="en" /> }} />,
    };
  }
  if (b.verified_ms != null) return { label: t("backups.check.checked", { time: ago(b.verified_ms) }), tone: "success", title: stamp(b.verified_ms) };
  return { label: t("backups.check.unchecked"), tone: "muted" };
}

/** Settings → Backups: the backup job, where copies go, the backup list, restore and undo. */
export function BackupsPanel({
  title,
  description,
  value: maintenance,
  locked,
  onChange,
}: {
  title: string;
  description: string;
  value: Doc["maintenance"];
  locked: (path: string) => boolean;
  onChange: (value: Doc["maintenance"]) => void;
}) {
  const { t } = useTranslation();
  const value = maintenance.backup;
  const jobsView = useMaintenance();
  // Loaded before Run now opens its confirmation, so the space and download sizes are there.
  useBucketEstimate(true);
  const jobs = jobsView.data;
  const running = jobs?.running ?? null;
  const job = jobs?.jobs.find((j) => j.job === "backup-database");
  const client = useQueryClient();
  const [wait, setWait] = useState<Wait | null>(null);
  const [applied, setApplied] = useState<Wait | null>(null);
  const [failure, setFailure] = useState<Error | null>(null);
  /** The backup whose restore failed, for the hint when its repair size was unknown. */
  const [failedRestore, setFailedRestore] = useState<string | null>(null);
  const view = useBackups(!!running || !!wait);
  const database = useDatabase();
  const { pause, error: pauseError } = useCleanupPause("backup_settings");
  const v = view.data;
  const busy = !!running || !!wait;

  const done = () => void client.invalidateQueries({ queryKey: ["backups"] });
  // A job that starts or ends changes the list: a new backup, a check result, a failed task.
  const active = !!running;
  useEffect(() => void client.invalidateQueries({ queryKey: ["backups"] }), [active, client]);
  const restart = async (action: Wait["action"], request: () => Promise<{ attempt: string }>, name?: string) => {
    setFailure(null);
    setFailedRestore(null);
    setApplied(null);
    try {
      const before = (await body(api.GET("/api/v1/status"))).started_ms;
      const { attempt } = await request();
      const mine: Wait = { action, attempt };
      setWait(mine);
      const result = await waitForRestart(before, {
        attempt,
        onProgress: (live) => setWait({ ...mine, live }),
      });
      if (result === "signed-out") {
        window.location.reload();
        return;
      }
      setApplied(mine);
      await client.invalidateQueries();
    } catch (e) {
      setFailure(e instanceof Error ? e : new Error(String(e)));
      setFailedRestore(name ?? null);
      done();
    } finally {
      setWait(null);
    }
  };
  // `expand_repairs` only after the user confirmed restoring more repairs than the normal storage.
  const restore = (name: string, expand: boolean) =>
    void restart(
      "restore",
      () =>
        body(
          api.POST("/api/v1/backups/{name}/restore", {
            params: { path: { name }, query: expand ? { expand_repairs: true } : undefined },
          }),
        ),
      name,
    );
  const verify = useMutation({
    mutationFn: (name: string) => body(api.POST("/api/v1/backups/{name}/verify", { params: { path: { name } } })),
    onSettled: done,
  });
  const unmeasured = failedRestore ? v?.backups.find((b) => b.name === failedRestore && b.repair_bytes == null) : undefined;
  const undo = () => void restart("undo", () => body(api.POST("/api/v1/backups/undo")));
  const dropUndo = useMutation({
    mutationFn: () => body(api.DELETE("/api/v1/backups/undo")),
    onSettled: () => {
      done();
      void client.invalidateQueries({ queryKey: ["par2-jobs"] });
    },
  });
  const dismiss = useMutation({ mutationFn: () => body(api.DELETE("/api/v1/backups/last-restore")), onSettled: done });
  const dropLegacy = useMutation({ mutationFn: () => body(api.DELETE("/api/v1/backups/legacy")), onSettled: done });
  const [legacyOpen, setLegacyOpen] = useState(false);

  const free = v?.free_bytes;
  const need = (v?.database_bytes ?? 0) * value.keep;
  const last = v?.last_restore;

  const setBackup = (backup: Partial<Doc["maintenance"]["backup"]>) => onChange({ ...maintenance, backup: { ...value, ...backup } });
  const upload = useUpload(busy, done);

  return (
    <SettingsSection title={title} description={description} actions={v && !v.unavailable_reason && upload.button}>
      {/* Nothing shows as available before the server says so. A failed refresh keeps the page. */}
      {!v ? (
        view.isError ? (
          <Failure error={view.error} />
        ) : (
          <Loading />
        )
      ) : v.unavailable_reason && database.data?.backend === "postgres" ? (
        <PostgresBackups />
      ) : v.unavailable_reason ? (
        <Empty title={t("backups.unavailable")}>
          <span lang="en" className="break-words">
            {v.unavailable_reason}
          </span>
        </Empty>
      ) : (
        <>
          {wait && (
            <Alert>
              <Loader2 className="animate-spin" />
              <AlertTitle>{wait.action === "restore" ? t("backups.wait.restoring") : t("backups.wait.undoing")}</AlertTitle>
              <AlertDescription>
                <p>
                  {wait.live ? (
                    wait.live.total ? (
                      <Trans
                        i18nKey="backups.wait.step_progress"
                        values={{ step: wait.live.step, done: bytes(wait.live.done), total: bytes(wait.live.total) }}
                        components={{ step: <span lang="en" /> }}
                      />
                    ) : (
                      <Trans i18nKey="backups.wait.step" values={{ step: wait.live.step }} components={{ step: <span lang="en" /> }} />
                    )
                  ) : (
                    t("backups.wait.restart")
                  )}
                </p>
                <p>{t("backups.wait.reload")}</p>
              </AlertDescription>
            </Alert>
          )}
          {pause && <CleanupPaused pause={pause} here />}
          {pauseError && <Failure error={pauseError} />}
          {failure && <Failure error={failure} />}
          {failure && unmeasured && v && (
            <div className="space-y-2">
              <p className="text-muted-foreground text-xs">
                {t("backups.restore.unmeasured_failed", { name: unmeasured.name, quota: bytes(v.repair_quota_bytes) })}
              </p>
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={busy || verify.isPending}
                onClick={() => verify.mutate(unmeasured.name)}
              >
                <ShieldCheck />
                {t("backups.restore.verify_first")}
              </Button>
              {verify.isError && <Failure error={verify.error} />}
            </div>
          )}
          {applied?.action === "restore" && v && last?.attempt !== applied.attempt && (
            <Alert variant="destructive">
              <CircleAlert />
              <AlertDescription>{t("backups.not_applied")}</AlertDescription>
            </Alert>
          )}
          {last && (last.failed || last.undo_failed || v?.undo) && (
            <Alert variant={last.failed || last.undo_failed ? "destructive" : "default"}>
              {last.failed || last.undo_failed ? <CircleAlert /> : <RotateCcw />}
              <AlertDescription className="space-y-2">
                {last.failed ? (
                  <>
                    <p>{t("backups.last.failed", { backup: last.backup })}</p>
                    <p lang="en" className="font-mono text-xs break-words">
                      {last.failed}
                    </p>
                  </>
                ) : (
                  <p>
                    {last.backup_created_ms != null
                      ? t("backups.last.restored_from", { backup: last.backup, date: stamp(last.backup_created_ms), time: ago(last.at_ms) })
                      : t("backups.last.restored", { backup: last.backup, time: ago(last.at_ms) })}
                  </p>
                )}
                {last.undo_failed && (
                  <>
                    <p>{t("backups.last.undo_failed")}</p>
                    <p lang="en" className="font-mono text-xs break-words">
                      {last.undo_failed}
                    </p>
                  </>
                )}
                <div className="flex flex-wrap gap-2">
                  {!last.failed && v?.undo && (
                    <>
                      <ConfirmButton
                        variant="outline"
                        label={t("backups.undo.button")}
                        disabled={busy}
                        title={t("backups.undo.title")}
                        message={t("backups.undo.message")}
                        confirm={t("backups.undo.confirm")}
                        onConfirm={undo}
                      />
                      <ConfirmButton
                        label={t("backups.undo_copy.button", { size: bytes(v.undo.size_bytes) })}
                        disabled={busy || dropUndo.isPending}
                        title={t("backups.undo_copy.title")}
                        message={t("backups.undo_copy.message")}
                        confirm={t("backups.undo_copy.confirm")}
                        onConfirm={() => dropUndo.mutate()}
                      />
                    </>
                  )}
                  {(last.failed || !v?.undo) && (
                    <Button type="button" variant="outline" size="sm" disabled={dismiss.isPending} onClick={() => dismiss.mutate()}>
                      {t("backups.dismiss")}
                    </Button>
                  )}
                </div>
                {dropUndo.isError && <Failure error={dropUndo.error} />}
                {dismiss.isError && <Failure error={dismiss.error} />}
              </AlertDescription>
            </Alert>
          )}
          {v?.task && (
            <Alert variant="destructive">
              <CircleAlert />
              <AlertTitle>
                {v.task.action === "verify"
                  ? t("backups.task.verify_failed")
                  : v.task.action === "undo"
                    ? t("backups.task.undo_stopped")
                    : t("backups.task.restore_stopped")}
              </AlertTitle>
              <AlertDescription>
                <p>{t("backups.task.when", { name: v.task.name, time: ago(v.task.finished_ms) })}</p>
                <p lang="en" className="font-mono text-xs break-words">
                  {v.task.reason}
                </p>
              </AlertDescription>
            </Alert>
          )}
          {v?.legacy && (
            <Alert>
              <CircleAlert />
              <AlertDescription className="space-y-2">
                <p>{t("backups.legacy.found", { count: v.legacy.folders, size: bytes(v.legacy.bytes) })}</p>
                <Button type="button" variant="outline" size="sm" disabled={dropLegacy.isPending} onClick={() => setLegacyOpen(true)}>
                  {t("backups.legacy.button")}
                </Button>
                {dropLegacy.isError && <Failure error={dropLegacy.error} />}
              </AlertDescription>
            </Alert>
          )}
          <TextConfirmDialog
            open={legacyOpen}
            onOpenChange={setLegacyOpen}
            title={t("backups.legacy.title")}
            message={t("backups.legacy.message", { count: v?.legacy?.folders ?? 0, size: bytes(v?.legacy?.bytes ?? 0) })}
            expected={t("backups.legacy.word")}
            confirm={t("backups.legacy.confirm")}
            onConfirm={() => dropLegacy.mutate()}
          />

          <NotRefreshed query={jobsView} />
          {jobsView.isError && !jobsView.data && <Failure error={jobsView.error} />}
          {job && (
            <JobCard
              job={job}
              running={running}
              scheduled={job.always_scheduled || maintenance.scheduled.includes(job.job)}
              locked={locked("maintenance.scheduled")}
              confirmNote={<BackupEstimate />}
              onScheduled={(on) =>
                onChange({
                  ...maintenance,
                  scheduled: on ? [...maintenance.scheduled, job.job] : maintenance.scheduled.filter((s) => s !== job.job),
                })
              }
            />
          )}

          <SettingGroup id="backup-list" aria-describedby="backup-list-hint" className="space-y-2">
            <h3 id="backup-list-label" className="text-muted-foreground text-xs font-medium tracking-wide uppercase">
              {t("backups.list.title")}
            </h3>
            <p id="backup-list-hint" className="text-muted-foreground text-xs">
              {t("backups.list.upload_hint")}
            </p>
            {upload.status}
            <NotRefreshed query={view} />
            {v.backups.length > 0 ? (
              <BackupList backups={v.backups} quota={v.repair_quota_bytes} busy={busy} onRestore={restore} onChanged={done} />
            ) : (
              <Empty title={t("backups.list.empty_title")}>{t("backups.list.empty")}</Empty>
            )}
          </SettingGroup>

          <SettingsPanel title={t("backups.storage.title")}>
            <Field
              id="backup-keep"
              layout="row"
              label={
                <>
                  {t("backups.storage.keep")}
                  <Locked locked={locked("maintenance.backup.keep")} />
                </>
              }
              hint={t("backups.storage.keep_hint")}
            >
              <NumberInput
                id="backup-keep"
                min={1}
                max={100}
                disabled={locked("maintenance.backup.keep")}
                value={value.keep}
                onChange={(keep) => setBackup({ keep })}
              />
              {v && v.database_bytes > 0 && !Number.isNaN(value.keep) && (
                <p className={free != null && need > free ? "text-warning-text text-xs" : "text-muted-foreground text-xs"}>
                  {free != null
                    ? t("backups.storage.need_free", { each: bytes(v.database_bytes), total: bytes(need), free: bytes(free) })
                    : t("backups.storage.need", { each: bytes(v.database_bytes), total: bytes(need) })}
                </p>
              )}
            </Field>
            <Field
              id="backup-dir"
              label={
                <>
                  {t("backups.storage.dir")}
                  <Locked locked={locked("maintenance.backup.dir")} />
                </>
              }
              error={v?.dir_error && <span lang="en">{v.dir_error}</span>}
              hint={t("backups.storage.dir_hint")}
            >
              <Input
                id="backup-dir"
                className="font-mono"
                placeholder={v?.dir}
                disabled={locked("maintenance.backup.dir")}
                value={value.dir}
                onChange={(e) => setBackup({ dir: e.target.value })}
              />
            </Field>
          </SettingsPanel>
        </>
      )}
    </SettingsSection>
  );
}

const steps = { code: <code className="break-all" /> };

/** Built-in backups cover SQLite only, so on PostgreSQL the page lists the steps to back up and restore by hand. */
function PostgresBackups() {
  const { t } = useTranslation();
  return (
    <SettingsPanel title={t("backups.postgres.title")}>
      <div className="space-y-3">
        <p className="text-muted-foreground">{t("backups.postgres.intro")}</p>
        <div className="space-y-1">
          <h4 className="font-medium">{t("backups.postgres.backup_title")}</h4>
          <ol className="list-decimal space-y-1 pl-5">
            <li>{t("backups.postgres.backup.stop")}</li>
            <li>
              <Trans i18nKey="backups.postgres.backup.dump" values={{ tool: "pg_dump" }} components={steps} />
            </li>
            <li>
              <Trans i18nKey="backups.postgres.backup.repairs" values={{ path: "/config/repairs" }} components={steps} />
            </li>
            <li>{t("backups.postgres.backup.bucket")}</li>
            <li>{t("backups.postgres.backup.start")}</li>
          </ol>
        </div>
      </div>
      <div className="space-y-3">
        <div className="space-y-1">
          <h4 className="font-medium">{t("backups.postgres.restore_title")}</h4>
          <ol className="list-decimal space-y-1 pl-5">
            <li>{t("backups.postgres.restore.stop")}</li>
            <li>{t("backups.postgres.restore.load")}</li>
            <li>{t("backups.postgres.restore.check")}</li>
            <li>{t("backups.postgres.restore.place")}</li>
            <li>{t("backups.postgres.restore.start")}</li>
          </ol>
        </div>
        <p className="text-muted-foreground text-xs">{t("backups.postgres.note")}</p>
      </div>
    </SettingsPanel>
  );
}

/** Repair files a backup restores, when a check of this build measured them. */
function RepairSize({ backup, quota }: { backup: Backup; quota: number }) {
  const { t } = useTranslation();
  if (backup.repair_bytes == null || !backup.repair_files) return null;
  const over = backup.repair_bytes > quota;
  return (
    <div className={over ? "text-warning-text text-xs" : "text-muted-foreground text-xs"}>
      {over
        ? t("backups.list.repairs_over", { count: backup.repair_files, size: bytes(backup.repair_bytes), quota: bytes(quota) })
        : t("backups.list.repairs", { count: backup.repair_files, size: bytes(backup.repair_bytes) })}
    </div>
  );
}

/** What a restore does with the backup's repair files, for the restore dialog. */
function restoreRepairs(t: TFunction, b: Backup, quota: number, expand: boolean): string | null {
  if (b.repair_bytes == null) return t("backups.restore.repairs_unknown", { quota: bytes(quota) });
  if (!b.repair_files) return null;
  const values = { count: b.repair_files, size: bytes(b.repair_bytes), quota: bytes(quota) };
  return expand ? t("backups.restore.repairs_expand", values) : t("backups.restore.repairs", values);
}

const reasonTone = (tone: Tone) => (tone === "destructive" ? "text-destructive" : "text-warning-text");

function BackupList({
  backups,
  quota,
  busy,
  onRestore,
  onChanged,
}: {
  backups: Backup[];
  quota: number;
  busy: boolean;
  onRestore: (name: string, expand: boolean) => void;
  onChanged: () => void;
}) {
  const { t } = useTranslation();
  /** Above the quota a restore first asks to expand repair storage, then for the typed word. */
  const [expanding, setExpanding] = useState<Backup | null>(null);
  const [restoring, setRestoring] = useState<{ backup: Backup; expand: boolean } | null>(null);
  const over = (b: Backup) => b.repair_bytes != null && b.repair_bytes > quota;
  const repairs = restoring && restoreRepairs(t, restoring.backup, quota, restoring.expand);
  const [noting, setNoting] = useState<Backup | null>(null);
  const [error, setError] = useState<Error | null>(null);
  const run = (request: Promise<unknown>) => {
    setError(null);
    request.catch((e: Error) => setError(e)).finally(onChanged);
  };
  const path = (name: string) => ({ params: { path: { name } } });
  return (
    <div className="space-y-2">
      <Panel>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>{t("backups.list.created")}</TableHead>
              <TableHead className="hidden xl:table-cell">{t("backups.list.kind")}</TableHead>
              <TableHead className="hidden text-right xl:table-cell">{t("backups.list.size")}</TableHead>
              <TableHead className="hidden text-right xl:table-cell">{t("backups.list.items")}</TableHead>
              <TableHead className="hidden xl:table-cell">{t("backups.list.check")}</TableHead>
              <TableHead className="w-0">
                <span className="sr-only">{t("backups.list.actions")}</span>
              </TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {backups.map((b) => {
              const { label, tone, reason, title } = check(t, b);
              return (
                <TableRow key={b.name}>
                  <TableCell className="w-full max-w-0 min-w-0 whitespace-normal">
                    <div className="flex items-center gap-1.5">
                      <span className="tabular-nums" title={stamp(b.created_ms)}>
                        {ago(b.created_ms)}
                      </span>
                      {b.pinned && <Pin className="text-muted-foreground size-3.5 shrink-0" aria-label={t("backups.list.pinned")} />}
                    </div>
                    <div className="text-muted-foreground truncate font-mono text-xs" title={b.source_name ?? b.name}>
                      {b.name}
                    </div>
                    {b.note && <div className="text-muted-foreground text-xs break-words">{b.note}</div>}
                    <RepairSize backup={b} quota={quota} />
                    {reason && <p className={cn("text-xs break-words xl:hidden", reasonTone(tone))}>{reason}</p>}
                    <div className="text-muted-foreground mt-1 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs xl:hidden">
                      <Badge variant="outline">{t(kinds[b.kind])}</Badge>
                      <span>{bytes(b.size_bytes)}</span>
                      <span title={title}>
                        <Status tone={tone}>{label}</Status>
                      </span>
                    </div>
                  </TableCell>
                  <TableCell className="hidden xl:table-cell">
                    <Badge variant="outline">{t(kinds[b.kind])}</Badge>
                  </TableCell>
                  <TableCell className="hidden text-right tabular-nums xl:table-cell">{bytes(b.size_bytes)}</TableCell>
                  <TableCell className="hidden text-right tabular-nums xl:table-cell">{b.items == null ? "–" : num(b.items)}</TableCell>
                  <TableCell className="hidden w-64 min-w-56 whitespace-normal xl:table-cell">
                    <span title={title}>
                      <Status tone={tone}>{label}</Status>
                    </span>
                    {reason && <p className={cn("mt-0.5 text-xs break-words", reasonTone(tone))}>{reason}</p>}
                  </TableCell>
                  <TableCell>
                    <RowActions
                      name={b.name}
                      actions={[
                        { label: t("backups.action.download"), icon: <Download />, href: fileUrl(b.name) },
                        {
                          label: t("backups.action.verify"),
                          icon: <ShieldCheck />,
                          disabled: busy,
                          onSelect: () => run(body(api.POST("/api/v1/backups/{name}/verify", path(b.name)))),
                        },
                        {
                          label: t("backups.action.restore"),
                          icon: <RotateCcw />,
                          disabled: busy || b.incomplete || b.newer,
                          onSelect: () => (over(b) ? setExpanding(b) : setRestoring({ backup: b, expand: false })),
                        },
                        {
                          label: b.pinned ? t("backups.action.unpin") : t("backups.action.pin"),
                          icon: b.pinned ? <PinOff /> : <Pin />,
                          onSelect: () => run(body(api.PATCH("/api/v1/backups/{name}", { ...path(b.name), body: { pinned: !b.pinned } }))),
                        },
                        { label: t("backups.action.note"), icon: <NotebookPen />, onSelect: () => setNoting(b) },
                        {
                          label: t("backups.action.delete"),
                          icon: <Trash2 />,
                          disabled: busy,
                          onSelect: () => run(body(api.DELETE("/api/v1/backups/{name}", path(b.name)))),
                          confirm: {
                            title: t("backups.delete.title"),
                            message: b.pinned ? t("backups.delete.message_pinned", { name: b.name }) : t("backups.delete.message", { name: b.name }),
                            confirm: t("backups.delete.confirm"),
                          },
                        },
                      ]}
                    />
                  </TableCell>
                </TableRow>
              );
            })}
          </TableBody>
        </Table>
      </Panel>
      {error && <Failure error={error} />}
      <ConfirmDialog
        open={!!expanding}
        onOpenChange={(open) => !open && setExpanding(null)}
        variant="default"
        title={t("backups.expand.title")}
        message={
          expanding?.repair_bytes != null &&
          t("backups.expand.message", {
            count: expanding.repair_files ?? 0,
            size: bytes(expanding.repair_bytes),
            over: bytes(expanding.repair_bytes - quota),
            quota: bytes(quota),
          })
        }
        confirm={t("backups.expand.confirm")}
        onConfirm={() => {
          if (expanding) setRestoring({ backup: expanding, expand: true });
          setExpanding(null);
        }}
      />
      <TextConfirmDialog
        open={!!restoring}
        onOpenChange={(open) => !open && setRestoring(null)}
        title={t("backups.restore.title")}
        message={
          restoring && (
            <>
              {t("backups.restore.message", { name: restoring.backup.name, date: stamp(restoring.backup.created_ms) })}
              {repairs && <span className="mt-2 block">{repairs}</span>}
            </>
          )
        }
        expected={t("backups.restore.word")}
        confirm={t("backups.restore.confirm")}
        onConfirm={() => {
          if (restoring) onRestore(restoring.backup.name, restoring.expand);
          setRestoring(null);
        }}
      />
      {noting && (
        <NoteDialog
          backup={noting}
          onClose={() => setNoting(null)}
          onSave={async (note) => {
            await body(api.PATCH("/api/v1/backups/{name}", { ...path(noting.name), body: { note } }));
            setNoting(null);
            onChanged();
          }}
        />
      )}
    </div>
  );
}

function NoteDialog({ backup, onClose, onSave }: { backup: Backup; onClose: () => void; onSave: (note: string) => Promise<void> }) {
  const { t } = useTranslation();
  const [note, setNote] = useState(backup.note);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<Error | null>(null);
  const guard = useDiscardGuard(note !== backup.note, onClose);
  return (
    <Dialog open onOpenChange={(open) => !open && !saving && guard.requestClose()}>
      <DialogContent>
        <form
          className="space-y-4"
          onSubmit={async (e) => {
            e.preventDefault();
            setSaving(true);
            setError(null);
            try {
              await onSave(note);
            } catch (err) {
              setError(err instanceof Error ? err : new Error(String(err)));
            } finally {
              setSaving(false);
            }
          }}
        >
          <DialogHeader>
            <DialogTitle>{t("backups.note.title")}</DialogTitle>
            <DialogDescription className="break-words">{backup.name}</DialogDescription>
          </DialogHeader>
          <Field id="backup-note" label={t("backups.note.label")} hint={`${num(note.length)} / ${num(NOTE_MAX)}`}>
            <Textarea id="backup-note" maxLength={NOTE_MAX} value={note} onChange={(e) => setNote(e.target.value)} />
          </Field>
          {error && <Failure error={error} />}
          <DialogFooter>
            <Button type="button" variant="outline" disabled={saving} onClick={guard.requestClose}>
              {t("common.cancel")}
            </Button>
            <Button disabled={saving}>{t("backups.note.save")}</Button>
          </DialogFooter>
        </form>
      </DialogContent>
      {guard.dialog}
    </Dialog>
  );
}

/** Uploads with `XMLHttpRequest`: `fetch` reports no upload progress. */
function useUpload(busy: boolean, onUploaded: () => void) {
  const { t } = useTranslation();
  const input = useRef<HTMLInputElement>(null);
  const [file, setFile] = useState<File | null>(null);
  const progressId = useId();
  const [sent, setSent] = useState<number | null>(null);
  /** Why the upload failed: the text the server or a proxy wrote, or `unreachable` when no answer came. */
  const [error, setError] = useState<{ text: string } | "unreachable" | null>(null);
  const upload = (picked: File) => {
    setFile(picked);
    setError(null);
    setSent(0);
    const xhr = new XMLHttpRequest();
    xhr.open("PUT", `/api/v1/backups/upload?name=${encodeURIComponent(picked.name)}`);
    xhr.setRequestHeader("Content-Type", "application/octet-stream");
    xhr.upload.onprogress = (e) => setSent(e.loaded);
    xhr.onload = () => {
      setSent(null);
      if (xhr.status === 201) {
        setFile(null);
        onUploaded();
        return;
      }
      let message = xhr.statusText || `HTTP ${xhr.status}`;
      try {
        message = (JSON.parse(xhr.responseText) as { error?: string }).error ?? message;
      } catch {
        // A proxy's error page is not JSON; keep the status text.
      }
      setError({ text: message });
    };
    xhr.onerror = () => {
      setSent(null);
      setError("unreachable");
    };
    xhr.send(picked);
  };
  const percent = file && sent != null && file.size > 0 ? (sent / file.size) * 100 : 0;
  const button = (
    <>
      <input
        ref={input}
        type="file"
        accept=".sqlite"
        hidden
        aria-label={t("backups.upload.file")}
        onChange={(e) => {
          const picked = e.target.files?.[0];
          e.target.value = "";
          if (picked) upload(picked);
        }}
      />
      <Button
        type="button"
        variant="outline"
        disabled={busy || sent != null}
        onClick={() => input.current?.click()}
      >
        {sent != null ? <Loader2 className="animate-spin" /> : <Upload />}
        {t("backups.upload.button")}
      </Button>
    </>
  );
  const status = (
    <>
      {file && sent != null && (
        <div className="space-y-1">
          <div className="text-muted-foreground flex justify-between gap-2 text-xs tabular-nums">
            <span id={progressId} className="min-w-0 truncate">{t("backups.upload.progress", { name: file.name })}</span>
            <span className="shrink-0">
              {bytes(sent)} / {bytes(file.size)}
            </span>
          </div>
          <div className="bg-muted h-1.5 overflow-hidden rounded-full" role="progressbar" aria-labelledby={progressId} aria-valuenow={Math.round(percent)}>
            <div className="bg-primary h-full transition-[width]" style={{ width: `${percent}%` }} />
          </div>
        </div>
      )}
      {error && (
        <Alert variant="destructive">
          <CircleAlert />
          <AlertDescription>
            <p className="wrap-anywhere">
              {error === "unreachable" ? (
                t("backups.upload.failed_unreachable", { name: file?.name ?? "" })
              ) : (
                <Trans
                  i18nKey="backups.upload.failed"
                  values={{ name: file?.name ?? "", error: error.text }}
                  components={{ error: <span lang="en" /> }}
                />
              )}
            </p>
            <p className="text-xs">{t("backups.upload.hint")}</p>
          </AlertDescription>
        </Alert>
      )}
    </>
  );
  return { button, status };
}
