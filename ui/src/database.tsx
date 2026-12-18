import { type ReactNode, useState, useSyncExternalStore } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { CircleAlert, DatabaseZap, Loader2, PlugZap, TriangleAlert } from "lucide-react";
import { Trans, useTranslation } from "react-i18next";
import { toast } from "sonner";
import { api, body, type Schemas } from "./api/client";
import { ago, bytes, num, pct, stamp } from "./format";
import type { MessageKey } from "./i18n";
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
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { ConfirmButton, Failure, Field, SettingsPanel, SettingsSection, Status, TextConfirmDialog } from "./ui";
import { notAPassword } from "./settings";

type Migration = Schemas["MigrationView"];

const KEY = "infinidysk.switch";
const SQLITE_COPY = "infinidysk.sqlite.pre-postgres";
const listeners = new Set<() => void>();

function read(): number | null {
  const value = Number(sessionStorage.getItem(KEY) ?? Number.NaN);
  return Number.isFinite(value) ? value : null;
}

function notify() {
  for (const listener of listeners) listener();
}

/** A switch to PostgreSQL in flight: the `started_ms` of the process that is restarting. Kept across reloads. */
export const switching = {
  get: read,
  begin(startedMs: number) {
    sessionStorage.setItem(KEY, String(startedMs));
    notify();
  },
  end() {
    sessionStorage.removeItem(KEY);
    notify();
  },
};

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useSwitching(): number | null {
  return useSyncExternalStore(subscribe, read);
}

const stages: Record<Schemas["ProgressStage"], MessageKey> = {
  copying: "database.stage.copying",
  syncing: "database.stage.syncing",
  verifying: "database.stage.verifying",
  switching: "database.stage.switching",
};

/** Settings → Database: which database runs, and moving from SQLite to PostgreSQL. */
export function DatabasePanel({ title, description }: { title: string; description: string }) {
  const { t } = useTranslation();
  const view = useQuery({
    queryKey: ["database"],
    queryFn: () => body(api.GET("/api/v1/database")),
    refetchInterval: (q) => (q.state.data?.migration ? 1000 : false),
  });
  const data = view.data;
  return (
    <SettingsSection title={title} description={description}>
      {!data ? (
        view.isError ? (
          <Failure error={view.error} />
        ) : (
          <p className="text-muted-foreground flex items-center gap-2">
            <Loader2 className="size-4 animate-spin" />
            {t("common.loading")}
          </p>
        )
      ) : (
        <SettingsPanel>
          <div className="space-y-1">
            <p className="flex flex-wrap items-center gap-x-2">
              {/* Product names, the same in every language. i18next-instrument-ignore-next-line */}
              <Status tone="success">{data.backend === "postgres" ? "PostgreSQL" : "SQLite"}</Status>
              {data.backend === "postgres" && data.target && <span className="text-muted-foreground font-mono break-all">{data.target}</span>}
              {data.env_managed && data.backend === "sqlite" && data.sqlite_path && <span className="text-muted-foreground font-mono break-all">{data.sqlite_path}</span>}
            </p>
            {data.env_managed ? (
              <p className="text-muted-foreground text-xs">
                <Trans i18nKey="database.env_managed" values={{ variable: "INFINIDYSK_DATABASE_URL" }} components={{ code: <code /> }} />
              </p>
            ) : data.backend === "sqlite" && !data.migration ? (
              <p className="text-muted-foreground text-xs">
                <Trans i18nKey="database.sqlite" values={{ path: data.sqlite_path }} components={{ code: <code className="break-all" /> }} />
              </p>
            ) : null}
          </div>
          {view.isError && <Failure error={view.error} />}
          {!data.env_managed && data.backend === "postgres" && <Rollback copy={data.rollback} />}
          {!data.env_managed && data.backend === "sqlite" && (data.migration ? <Move migration={data.migration} target={data.target} /> : <Start folder={data.sqlite_path?.replace(/\/[^/]*$/, "") || "/"} />)}
        </SettingsPanel>
      )}
    </SettingsSection>
  );
}

function Rollback({ copy }: { copy: Schemas["DatabaseView"]["rollback"] }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [selected, setSelected] = useState<string>();
  const remove = useMutation({
    mutationFn: (revision: string) => body(api.DELETE("/api/v1/database/rollback/{revision}", { params: { path: { revision } } })),
    onSuccess: (_, revision) => {
      client.setQueryData<Schemas["DatabaseView"]>(["database"], (data) =>
        data?.rollback?.status === "ready" && data.rollback.revision === revision ? { ...data, rollback: null } : data,
      );
      toast.success(t("database.rollback.deleted"));
    },
    onSettled: () => {
      void client.invalidateQueries({ queryKey: ["database"] });
      void client.invalidateQueries({ queryKey: ["par2-jobs"] });
    },
  });
  if (!copy && !remove.isError) return null;
  return (
    <div className="space-y-2">
      {copy?.status === "blocked" && (
        <p className="text-warning-text flex items-start gap-2 break-words" lang="en">
          <TriangleAlert className="mt-0.5 size-4 shrink-0" />
          {copy.reason}
        </p>
      )}
      {copy?.status === "ready" && (
        <>
          <p className="font-medium">{t("database.rollback.label", { size: bytes(copy.size_bytes) })}</p>
          <p className="text-muted-foreground text-xs">
            <Trans i18nKey="database.rollback.hint" values={{ file: SQLITE_COPY }} components={{ code: <code className="break-all" /> }} />
          </p>
          <Button type="button" variant="outline" size="sm" disabled={remove.isPending} onClick={() => setSelected(copy.revision)}>
            {remove.isPending && <Loader2 className="animate-spin" />}
            {t("database.rollback.delete")}
          </Button>
          <TextConfirmDialog
            key={copy.revision}
            open={selected === copy.revision}
            onOpenChange={() => setSelected(undefined)}
            title={t("database.rollback.title")}
            message={t("database.rollback.message")}
            // Product name, the same in every language. i18next-instrument-ignore-next-line
            expected="SQLite"
            confirm={t("database.rollback.delete")}
            onConfirm={() => remove.mutate(copy.revision)}
          />
        </>
      )}
      {remove.isError && <Failure error={remove.error} />}
    </div>
  );
}

/** No move yet: a URL, a read-only test, and the start of the copy. `folder` holds the SQLite file. */
function Start({ folder }: { folder: string }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [url, setUrl] = useState("");
  const [confirming, setConfirming] = useState(false);
  const check = useMutation({ mutationFn: (target: string) => body(api.POST("/api/v1/database/check", { body: { url: target } })) });
  const start = useMutation({
    mutationFn: (target: string) => body(api.POST("/api/v1/database/migration", { body: { url: target } })),
    onSuccess: () => void client.invalidateQueries({ queryKey: ["database"] }),
  });
  const tested = check.data && check.variables === url ? check.data : undefined;
  const failed = check.variables === url ? (check.error?.message ?? tested?.error) : undefined;
  return (
    <div className="space-y-4">
      <Field id="database-url" label={t("database.url.label")} hint={t("database.url.hint")}>
        <Input
          id="database-url"
          type="password"
          className="font-mono"
          {...notAPassword}
          // An example URL, the same in every language. i18next-instrument-ignore-next-line
          placeholder="postgres://infinidysk:secret@db:5432/infinidysk"
          value={url}
          onChange={(e) => setUrl(e.target.value.trim())}
        />
      </Field>
      <div className="flex flex-wrap items-center gap-3">
        <Button type="button" variant="outline" disabled={check.isPending || !url} onClick={() => check.mutate(url)}>
          {check.isPending ? <Loader2 className="animate-spin" /> : <PlugZap />}
          {t("database.url.test")}
        </Button>
        {!check.isPending &&
          (failed ? (
            <p className="text-destructive flex items-start gap-2">
              <CircleAlert className="mt-0.5 size-4 shrink-0" />
              <span lang="en">{failed}</span>
            </p>
          ) : (
            tested && (
              <Status tone="success">
                {t("database.url.ready")}
                <span className="text-muted-foreground font-mono">{tested.version}</span>
              </Status>
            )
          ))}
      </div>
      {tested?.warnings.map((warning) => (
        <p key={warning} className="text-warning-text flex items-start gap-2 text-xs">
          <TriangleAlert className="mt-0.5 size-4 shrink-0" />
          <span lang="en">{warning}</span>
        </p>
      ))}
      <div className="flex flex-col gap-2 border-t pt-4 sm:flex-row sm:items-center">
        <Button type="button" disabled={!url || start.isPending} onClick={() => setConfirming(true)}>
          {start.isPending ? <Loader2 className="animate-spin" /> : <DatabaseZap />}
          {t("database.copy.button")}
        </Button>
        {start.isError && start.variables === url && <Failure error={start.error} />}
      </div>
      <Confirm
        open={confirming}
        onOpenChange={setConfirming}
        title={t("database.copy.title")}
        confirm={t("database.copy.confirm")}
        onConfirm={() => start.mutate(url)}
      >
        <Trans i18nKey="database.copy.message" values={{ folder }} components={{ code: <code className="break-all" /> }} />
      </Confirm>
    </div>
  );
}

/** A move in progress: the copy, the sync, and the switch. */
function Move({ migration, target }: { migration: Migration; target?: string | null }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [confirming, setConfirming] = useState(false);
  const refresh = () => void client.invalidateQueries({ queryKey: ["database"] });
  const cancel = useMutation({
    mutationFn: () => body(api.DELETE("/api/v1/database/migration")),
    onSuccess: (done) => done.warnings.forEach((warning) => toast.warning(<span lang="en">{warning}</span>, { duration: Infinity })),
    onSettled: refresh,
  });
  const cutover = useMutation({
    mutationFn: () => body(api.POST("/api/v1/database/cutover")),
    onSuccess: (started) => switching.begin(started.started_ms),
    onError: refresh,
  });
  const copying = migration.state === "copying";
  const percent = migration.total > 0 ? Math.min(100, (migration.done / migration.total) * 100) : undefined;
  const label = migration.stage ? t(stages[migration.stage]) : t("database.stage.preparing");
  return (
    <div className="space-y-4">
      {target && (
        <p className="text-muted-foreground text-xs">
          <Trans i18nKey="database.move.target" values={{ target }} components={{ target: <span className="font-mono break-all" /> }} />
        </p>
      )}
      {copying ? (
        <div className="space-y-1.5">
          <div className="flex items-center justify-between gap-2 text-xs">
            <span className="flex min-w-0 items-center gap-2">
              <Loader2 className="text-primary size-3.5 shrink-0 animate-spin" />
              <span className="truncate">
                {label}
                {migration.table && <span className="text-muted-foreground font-mono"> · {migration.table}</span>}
              </span>
            </span>
            <span className="text-muted-foreground shrink-0 tabular-nums">
              {migration.total ? `${num(migration.done)} / ${num(migration.total)} · ${pct(percent!)}` : ""}
            </span>
          </div>
          <div
            className="bg-muted h-1.5 overflow-hidden rounded-full"
            role="progressbar"
            aria-label={label}
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={percent}
          >
            <div
              className={percent === undefined ? "bg-primary/40 h-full w-1/3 motion-safe:animate-pulse" : "bg-primary h-full transition-[width]"}
              style={percent === undefined ? undefined : { width: `${percent}%` }}
            />
          </div>
        </div>
      ) : migration.state === "syncing" ? (
        <dl className="space-y-2 text-sm">
          <div className="flex flex-wrap justify-between gap-x-4 gap-y-1">
            <dt className="text-muted-foreground">{t("database.move.copy")}</dt>
            <dd>
              <Status tone="success">{t("database.move.in_sync")}</Status>
            </dd>
          </div>
          <div className="flex flex-wrap justify-between gap-x-4 gap-y-1">
            <dt className="text-muted-foreground">{t("database.move.pending")}</dt>
            <dd className="tabular-nums">{migration.pending_changes == null ? t("database.move.checking") : num(migration.pending_changes)}</dd>
          </div>
          <div className="flex flex-wrap justify-between gap-x-4 gap-y-1">
            <dt className="text-muted-foreground">{t("database.move.synced")}</dt>
            <dd title={migration.synced_at_ms == null ? undefined : stamp(migration.synced_at_ms)}>
              {migration.synced_at_ms == null ? t("database.move.not_yet") : ago(migration.synced_at_ms)}
            </dd>
          </div>
        </dl>
      ) : (
        <p className="flex items-center gap-2 text-sm">
          <Loader2 className="text-primary size-4 animate-spin" />
          {t("database.move.switching")}
        </p>
      )}
      {migration.error && (
        <div className="space-y-1">
          <Status tone="destructive">{t("database.move.problem")}</Status>
          <p lang="en" className="text-destructive text-xs break-words">
            {migration.error}
          </p>
        </div>
      )}
      <div className="flex flex-col gap-2 border-t pt-4 sm:flex-row sm:items-center">
        {migration.state === "syncing" && (
          <Button type="button" disabled={cutover.isPending || cancel.isPending} onClick={() => setConfirming(true)}>
            {cutover.isPending ? <Loader2 className="animate-spin" /> : <DatabaseZap />}
            {t("database.switch.button")}
          </Button>
        )}
        {migration.state !== "cutover" && (
          <ConfirmButton
            label={cancel.isPending ? t("database.cancel.pending") : t("common.cancel")}
            variant="outline"
            disabled={cancel.isPending || cutover.isPending}
            title={t("database.cancel.title")}
            message={t("database.cancel.message")}
            confirm={t("database.cancel.confirm")}
            onConfirm={() => cancel.mutate()}
          />
        )}
        {cancel.isError && <Failure error={cancel.error} />}
        {cutover.isError && <Failure error={cutover.error} />}
      </div>
      <Confirm
        open={confirming}
        onOpenChange={setConfirming}
        title={t("database.switch.title")}
        confirm={t("database.switch.confirm")}
        onConfirm={() => cutover.mutate()}
      >
        <Trans i18nKey="database.switch.message" values={{ file: SQLITE_COPY }} components={{ code: <code /> }} />
      </Confirm>
    </div>
  );
}

/** Asks before a non-destructive step. */
function Confirm({
  open,
  onOpenChange,
  title,
  confirm,
  onConfirm,
  children,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  confirm: string;
  onConfirm: () => void;
  children: ReactNode;
}) {
  const { t } = useTranslation();
  return (
    <AlertDialog open={open} onOpenChange={onOpenChange}>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>{title}</AlertDialogTitle>
          <AlertDialogDescription className="break-words">{children}</AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>{t("database.not_now")}</AlertDialogCancel>
          <AlertDialogAction onClick={onConfirm}>{confirm}</AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}
