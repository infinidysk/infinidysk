import { type ReactNode, type Ref } from "react";
import type { TFunction } from "i18next";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { CircleAlert, Info, Loader2, PlugZap, TriangleAlert } from "lucide-react";
import { toast } from "sonner";
import { api, body, HttpError, type Schemas } from "../api/client";
import { bytes, millis } from "../format";
import type { MessageKey } from "../i18n";
import { type BucketGate, keyProblem, sameConnection } from "../par2-bucket";
import { MASK, notAPassword, usePatchSettings } from "../settings";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Failure, Field, Locked, SettingsPanel, Status, type Tone, Toggle } from "../ui";

type Bucket = Schemas["Par2Bucket"];
type View = Schemas["SettingsView"];
type Estimate = Schemas["BucketEstimate"];

const PATH = "par2_bucket";

/** The bucket's live state. Health shares this query. */
export function useBucketStatus(enabled: boolean) {
  return useQuery({
    queryKey: ["par2", "bucket"],
    queryFn: () => body(api.GET("/api/v1/health/par2/bucket")),
    enabled,
    refetchInterval: (q) => (q.state.data?.connection.state === "connecting" ? 2000 : 30_000),
  });
}

/** What turning the bucket on or off, or a SQLite backup, would move. Read from the local catalog only. */
export function useBucketEstimate(enabled: boolean) {
  return useQuery({
    queryKey: ["par2", "bucket", "estimate"],
    queryFn: () => body(api.GET("/api/v1/health/par2/bucket/estimate")),
    enabled,
    staleTime: 10_000,
  });
}

/** Tests a draft connection. It changes no settings; the server keeps the latest passed test for a save. */
export function useBucketCheck() {
  return useMutation({
    mutationFn: (bucket: Bucket) => body(api.POST("/api/v1/health/par2/bucket/check", { body: bucket })),
  });
}

type Check = ReturnType<typeof useBucketCheck>;

/** The latest answered test with the draft it sent, for `bucketGate`. */
export const tested = (check: Check) => (check.isSuccess && check.variables ? { bucket: check.variables, check: check.data } : undefined);

/** The sentence about repairs kept only in the bucket, for turning it off. `null` while the count loads. */
export function bucketOffMessage(t: TFunction, estimate: Estimate | undefined, failed: boolean): string | null {
  if (estimate)
    return estimate.bucket_only.articles > 0
      ? t("settings.par2_bucket.off.bucket_only", { count: estimate.bucket_only.articles })
      : t("settings.par2_bucket.off.none");
  return failed ? t("settings.par2_bucket.off.unknown") : null;
}

/** The sentences a SQLite backup confirmation adds: free space, and downloads of repairs kept only in the bucket. */
export function BackupEstimate() {
  const { t } = useTranslation();
  const estimate = useBucketEstimate(true);
  const backup = estimate.data?.backup;
  // An unknown size is said, not left out. PostgreSQL has no SQLite size and adds nothing.
  if (estimate.isError) return <span className="mt-2 block">{t("backups.estimate.unknown")}</span>;
  if (backup?.sqlite_file_bytes == null) return null;
  // Inside a dialog description paragraph, so each sentence is a block span rather than a paragraph.
  return (
    <>
      <span className="mt-2 block">{t("backups.estimate.space", { size: bytes(backup.sqlite_file_bytes) })}</span>
      {backup.get_bytes > 0 && (
        <span className="text-foreground mt-2 block">{t("backups.estimate.download", { size: bytes(backup.get_bytes) })}</span>
      )}
    </>
  );
}

const steps: Record<Schemas["StepName"], MessageKey> = {
  create_only: "settings.par2_bucket.step.create_only",
  read_back: "settings.par2_bucket.step.read_back",
  repeat_create: "settings.par2_bucket.step.repeat_create",
  plain_write: "settings.par2_bucket.step.plain_write",
  absent_read: "settings.par2_bucket.step.absent_read",
};

type State = Schemas["RepairBucketState"]["state"];

const stateLabels: Record<State, MessageKey> = {
  disabled: "settings.par2_bucket.state.disabled",
  off: "settings.par2_bucket.state.off",
  unbound: "settings.par2_bucket.state.unbound",
  reconnect: "settings.par2_bucket.state.reconnect",
  connecting: "settings.par2_bucket.state.connecting",
  ready: "settings.par2_bucket.state.ready",
  unavailable: "settings.par2_bucket.state.unavailable",
  mismatch: "settings.par2_bucket.state.mismatch",
};

const stateTones: Record<State, Tone> = {
  disabled: "muted",
  off: "muted",
  unbound: "warning",
  reconnect: "warning",
  connecting: "primary",
  ready: "success",
  unavailable: "destructive",
  mismatch: "destructive",
};

/** A saved key: typing replaces it, and an empty field keeps it. */
function KeyInput({
  id,
  value,
  saved,
  secret,
  disabled,
  onChange,
}: {
  id: string;
  value: string;
  saved: string;
  secret?: boolean;
  disabled: boolean;
  onChange: (value: string) => void;
}) {
  const { t } = useTranslation();
  const stored = value === MASK;
  return (
    <Input
      id={id}
      type={secret || stored ? "password" : "text"}
      className="font-mono"
      {...notAPassword}
      autoCapitalize="off"
      spellCheck={false}
      disabled={disabled}
      // The mask of a saved key. i18next-instrument-ignore-next-line
      placeholder={stored ? "••••••••" : t("settings.secret.not_set")}
      value={stored ? "" : value}
      onChange={(e) => onChange(e.target.value || (saved === MASK ? MASK : ""))}
    />
  );
}

/**
 * Settings › Health › PAR2 bucket: the two storage choices, the connection and its test. The page's save sends them
 * with the rest of the category; `gate` tells it when a test must pass first.
 */
export function BucketSettings({
  view,
  draft,
  gate,
  check,
  locked,
  saveError,
  testRef,
  onChange,
}: {
  view: View;
  draft: Bucket;
  gate: BucketGate;
  check: Check;
  locked: (path: string) => boolean;
  /** The last save's error on this field, while the field is as it was saved. */
  saveError: (path: string) => ReactNode;
  testRef: Ref<HTMLButtonElement>;
  onChange: (patch: Partial<Bucket>) => void;
}) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const saved = view.settings.par2_bucket;
  const statusQuery = useBucketStatus(true);
  const status = statusQuery.data;
  const estimate = useBucketEstimate(true);
  const reconnect = usePatchSettings();
  const state = status?.connection;
  // Unknown until the status loads; the test itself then answers.
  const running = state?.state !== "disabled";
  const repairOn = view.settings.experiments.includes("par2-repair") || view.env_experiments.includes("par2-repair");
  const fieldLocked = (field: keyof Bucket) => locked(`${PATH}.${field}`);

  const envKey = fieldLocked("access_key_id") || fieldLocked("secret_access_key");
  const keys = keyProblem(draft, saved, { keyId: fieldLocked("access_key_id"), secret: fieldLocked("secret_access_key") });

  const set = (patch: Partial<Bucket>) => {
    onChange(patch);
    if (check.isError) check.reset();
  };
  const checkedDraft = !!check.variables && sameConnection(check.variables, draft);
  const checkFieldError = (field: keyof Bucket) =>
    checkedDraft && check.error instanceof HttpError && check.error.path === `${PATH}.${field}` ? check.error.message : undefined;
  const fieldError = (field: keyof Bucket): ReactNode => {
    const server = saveError(`${PATH}.${field}`);
    if (server) return server;
    const tested = checkFieldError(field);
    if (tested)
      return (
        <span role="alert" lang="en">
          {tested}
        </span>
      );
    if (field === "access_key_id" && keys === "moved") return t("settings.par2_bucket.keys.moved");
    if (field === "access_key_id" && keys === "env_moved") return t("settings.par2_bucket.keys.env_moved");
    if (field === "secret_access_key" && keys === "rekeyed") return t("settings.par2_bucket.keys.rekeyed");
    return undefined;
  };
  // A failure the test could not tie to a field: a 409 (experiment not running) or a client the settings cannot build.
  const checkFailure =
    checkedDraft && check.error && !(check.error instanceof HttpError && check.error.path?.startsWith(`${PATH}.`)) ? check.error : null;

  const pathStyleError = fieldError("path_style");
  const turningOn = draft.enabled && !saved.enabled;
  const e = estimate.data;
  const result = gate.result;
  const sameAsSaved = sameConnection(draft, saved) && draft.enabled === saved.enabled;
  // A passed test of the saved settings reconnects a bucket that is not uploading: a save with no changes binds it.
  const canReconnect =
    saved.enabled &&
    sameAsSaved &&
    !!result?.ok &&
    !!state &&
    (state.state === "unbound" ||
      state.state === "reconnect" ||
      state.state === "unavailable" ||
      (state.state === "ready" && status?.needs_write_test));
  const doReconnect = () =>
    reconnect.mutate(
      { revision: view.revision, changes: {} },
      {
        onSuccess: () => {
          toast.success(t("settings.par2_bucket.reconnect.done"));
          check.reset();
        },
        // A failed reconnection may follow a save that went through.
        onSettled: () => {
          void client.invalidateQueries({ queryKey: ["settings"] });
          void client.invalidateQueries({ queryKey: ["par2"] });
          void client.invalidateQueries({ queryKey: ["par2-jobs"] });
        },
      },
    );

  const label = (text: string, field: keyof Bucket) => (
    <>
      {text}
      <Locked locked={fieldLocked(field)} />
    </>
  );
  const stateDetail =
    state?.state === "off" && state.bound
      ? t("settings.par2_bucket.state.off_bound")
      : state?.state === "ready" && status?.needs_write_test
        ? t("settings.par2_bucket.state.untested")
        : state?.state === "ready" && !state.uploads
          ? t("settings.par2_bucket.state.paused")
          : null;

  return (
    <>
      {!running && (
        <Alert>
          <Info />
          <AlertDescription>
            <p>
              <Trans i18nKey="settings.par2_bucket.not_running" components={{ link: <Link className="underline" to="/settings/experiments" /> }} />
            </p>
          </AlertDescription>
        </Alert>
      )}
      <SettingsPanel title={t("settings.par2_bucket.title")}>
        <div className="space-y-3">
          <Toggle
            id="bucket-enabled"
            label={label(t("settings.par2_bucket.store"), "enabled")}
            hint={t("settings.par2_bucket.store_hint")}
            disabled={fieldLocked("enabled")}
            checked={draft.enabled}
            onChange={(enabled) => onChange({ enabled })}
          />
          {turningOn && (
            <Alert>
              <Info />
              <AlertDescription className="space-y-2">
                {e ? (
                  <>
                    <p>
                      {e.upload.articles === 0
                        ? t("settings.par2_bucket.on.nothing")
                        : e.upload.scope === "bound_bucket"
                          ? t("settings.par2_bucket.on.upload_rest", {
                              count: e.upload.articles,
                              size: bytes(e.upload.put_bytes),
                              read: bytes(e.upload.verify_get_bytes),
                            })
                          : t("settings.par2_bucket.on.upload", {
                              count: e.upload.articles,
                              size: bytes(e.upload.put_bytes),
                              read: bytes(e.upload.verify_get_bytes),
                            })}
                    </p>
                    {e.backup.sqlite_file_bytes != null && (
                      <p>{t("settings.par2_bucket.on.backup", { size: bytes(e.backup.sqlite_file_bytes) })}</p>
                    )}
                  </>
                ) : estimate.isError ? (
                  <p>{t("settings.par2_bucket.on.unknown")}</p>
                ) : (
                  <p className="text-muted-foreground">{t("common.loading")}</p>
                )}
                <p>{t("settings.par2_bucket.on.costs")}</p>
              </AlertDescription>
            </Alert>
          )}
          {gate.turningOff && (
            <Alert>
              <TriangleAlert className="text-warning-text" />
              <AlertDescription>
                <p>{bucketOffMessage(t, e, estimate.isError) ?? t("common.loading")}</p>
              </AlertDescription>
            </Alert>
          )}
        </div>
        <Toggle
          id="bucket-recovery"
          label={label(t("settings.par2_bucket.recovery"), "save_recovery")}
          hint={
            <>
              {t("settings.par2_bucket.recovery_hint")}
              {!draft.enabled ? (
                <span className="mt-1 block">{t("settings.par2_bucket.recovery_needs_store")}</span>
              ) : (
                draft.save_recovery &&
                !repairOn && <span className="mt-1 block">{t("settings.par2_bucket.recovery_needs_repair")}</span>
              )}
            </>
          }
          disabled={fieldLocked("save_recovery") || !draft.enabled}
          checked={draft.enabled && draft.save_recovery}
          onChange={(save_recovery) => onChange({ save_recovery })}
        />
        {state && running && (state.state !== "off" || state.bound) && (
          <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-1">
            <span className="font-medium">{t("settings.par2_bucket.state.label")}</span>
            <span className="flex min-w-0 flex-wrap items-center gap-x-2 text-sm">
              <Status tone={stateTones[state.state]}>{t(stateLabels[state.state])}</Status>
              {stateDetail && <span className="text-muted-foreground text-xs">{stateDetail}</span>}
            </span>
          </div>
        )}
        {statusQuery.isError && <Failure error={statusQuery.error} />}
        {/* Detaching the bucket goes here, below its state; fetching recovery data is a Maintenance job. */}
      </SettingsPanel>

      <SettingsPanel title={t("settings.par2_bucket.connection")}>
        <Field
          id="bucket-endpoint"
          label={label(t("settings.par2_bucket.endpoint"), "endpoint")}
          hint={t("settings.par2_bucket.endpoint_hint")}
          error={fieldError("endpoint")}
        >
          <Input
            id="bucket-endpoint"
            type="url"
            inputMode="url"
            className="font-mono"
            autoComplete="off"
            spellCheck={false}
            // An example address. i18next-instrument-ignore-next-line
            placeholder="https://s3.example.com"
            disabled={fieldLocked("endpoint")}
            value={draft.endpoint}
            onChange={(ev) => set({ endpoint: ev.target.value })}
          />
        </Field>
        <Field
          id="bucket-name"
          layout="row"
          label={label(t("settings.par2_bucket.bucket"), "bucket")}
          hint={t("settings.par2_bucket.bucket_hint")}
          error={fieldError("bucket")}
        >
          <Input
            id="bucket-name"
            className="font-mono"
            autoComplete="off"
            autoCapitalize="off"
            spellCheck={false}
            // An example bucket name. i18next-instrument-ignore-next-line
            placeholder="infinidysk-repairs"
            disabled={fieldLocked("bucket")}
            value={draft.bucket}
            onChange={(ev) => set({ bucket: ev.target.value })}
          />
        </Field>
        <Field
          id="bucket-region"
          layout="row"
          label={label(t("settings.par2_bucket.region"), "region")}
          hint={t("settings.par2_bucket.region_hint")}
          error={fieldError("region")}
        >
          <Input
            id="bucket-region"
            className="font-mono"
            autoComplete="off"
            autoCapitalize="off"
            spellCheck={false}
            // An example region. i18next-instrument-ignore-next-line
            placeholder="us-east-1"
            disabled={fieldLocked("region")}
            value={draft.region}
            onChange={(ev) => set({ region: ev.target.value })}
          />
        </Field>
        <Field
          id="bucket-prefix"
          layout="row"
          label={label(t("settings.par2_bucket.prefix"), "prefix")}
          hint={t("settings.par2_bucket.prefix_hint")}
          error={fieldError("prefix")}
        >
          <Input
            id="bucket-prefix"
            className="font-mono"
            autoComplete="off"
            autoCapitalize="off"
            spellCheck={false}
            // The default prefix. i18next-instrument-ignore-next-line
            placeholder="infinidysk/"
            disabled={fieldLocked("prefix")}
            value={draft.prefix}
            onChange={(ev) => set({ prefix: ev.target.value })}
          />
        </Field>
        <div className="space-y-1.5">
          <Toggle
            id="bucket-path-style"
            label={label(t("settings.par2_bucket.path_style"), "path_style")}
            hint={t("settings.par2_bucket.path_style_hint")}
            disabled={fieldLocked("path_style")}
            checked={draft.path_style}
            onChange={(path_style) => set({ path_style })}
          />
          {pathStyleError && <p className="text-destructive text-xs">{pathStyleError}</p>}
        </div>
        <Field
          id="bucket-key-id"
          layout="row"
          label={label(t("settings.par2_bucket.key_id"), "access_key_id")}
          hint={t("settings.par2_bucket.keys_hint")}
          error={fieldError("access_key_id")}
        >
          <KeyInput
            id="bucket-key-id"
            value={draft.access_key_id}
            saved={saved.access_key_id}
            disabled={fieldLocked("access_key_id")}
            onChange={(access_key_id) => set({ access_key_id })}
          />
        </Field>
        <Field id="bucket-secret" layout="row" label={label(t("settings.par2_bucket.secret"), "secret_access_key")} error={fieldError("secret_access_key")}>
          <KeyInput
            id="bucket-secret"
            secret
            value={draft.secret_access_key}
            saved={saved.secret_access_key}
            disabled={fieldLocked("secret_access_key")}
            onChange={(secret_access_key) => set({ secret_access_key })}
          />
          {(draft.access_key_id === MASK || draft.secret_access_key === MASK) && !envKey && (
            <Button type="button" variant="link" size="xs" onClick={() => set({ access_key_id: "", secret_access_key: "" })}>
              {t("settings.par2_bucket.keys.clear")}
            </Button>
          )}
        </Field>

        <div className="space-y-3">
          <div className="flex flex-wrap items-center gap-3">
            {/* Stays focusable when it cannot run, so a blocked save can move focus here; the reason shows above. */}
            <Button
              ref={testRef}
              type="button"
              variant="outline"
              aria-describedby="bucket-test-hint"
              aria-disabled={!running || !!keys || undefined}
              className="aria-disabled:opacity-50"
              disabled={check.isPending}
              onClick={() => {
                if (running && !keys) check.mutate(draft);
              }}
            >
              {check.isPending ? <Loader2 className="animate-spin" /> : <PlugZap />}
              {t("common.test_connection")}
            </Button>
            {canReconnect && (
              <Button type="button" variant="outline" disabled={reconnect.isPending} onClick={doReconnect}>
                {reconnect.isPending && <Loader2 className="animate-spin" />}
                {t("settings.par2_bucket.reconnect.button")}
              </Button>
            )}
          </div>
          <p id="bucket-test-hint" className="text-muted-foreground text-xs">
            {gate.blocked
              ? t("settings.par2_bucket.test.needed")
              : canReconnect
                ? t("settings.par2_bucket.reconnect.hint")
                : t("settings.par2_bucket.test.hint")}
          </p>
          <div aria-live="polite" className="space-y-3">
          {reconnect.isError && <Failure error={reconnect.error} />}
          {checkFailure && (
            <p role="alert" className="text-destructive flex min-w-0 items-start gap-2">
              <CircleAlert className="mt-0.5 size-4 shrink-0" />
              <span lang={checkFailure instanceof HttpError || checkFailure instanceof TypeError ? "en" : undefined} className="min-w-0 break-words">
                {checkFailure.message}
              </span>
            </p>
          )}
          {gate.stale && !check.isPending && <p className="text-muted-foreground text-xs">{t("settings.par2_bucket.test.stale")}</p>}
          {result && !check.isPending && <CheckResult result={result} />}
          </div>
        </div>
      </SettingsPanel>
    </>
  );
}

/** A finished connection test: the outcome and reason, how the bucket would be written, each step and what it left. */
function CheckResult({ result }: { result: Schemas["BucketCheck"] }) {
  const { t } = useTranslation();
  return (
    <div className="space-y-2 text-sm">
      {result.ok ? (
        <Status tone="success" className="whitespace-normal">
          {t("settings.par2_bucket.test.passed", { time: millis(result.latency_ms) })}
        </Status>
      ) : (
        <div role="alert" className="space-y-1">
          <p className="text-destructive flex items-start gap-2">
            <CircleAlert className="mt-0.5 size-4 shrink-0" />
            {t("settings.par2_bucket.test.failed", { time: millis(result.latency_ms) })}
          </p>
          {result.message && (
            <p lang="en" className="break-words">
              {result.message}
            </p>
          )}
        </div>
      )}
      {result.write_mode === "conditional" && <p className="text-muted-foreground text-xs">{t("settings.par2_bucket.test.conditional")}</p>}
      {result.write_mode === "check_then_write" && (
        <p className="text-warning-text flex items-start gap-1.5 text-xs">
          <TriangleAlert className="mt-px size-3.5 shrink-0" />
          {result.conditional_writes === "rejected" ? t("settings.par2_bucket.test.rejected") : t("settings.par2_bucket.test.ignored")}
        </p>
      )}
      {result.steps.length > 0 && (
        <ul className="divide-y rounded-md border text-xs">
          {result.steps.map((s, i) => (
            <li key={i} className="flex items-center justify-between gap-3 px-3 py-2">
              <Status tone={s.ok ? "success" : "destructive"} className="whitespace-normal">
                {t(steps[s.name])}
              </Status>
              <span className="text-muted-foreground shrink-0 tabular-nums">
                {s.ok ? t("settings.par2_bucket.step.passed", { time: millis(s.latency_ms) }) : t("settings.par2_bucket.step.failed", { time: millis(s.latency_ms) })}
              </span>
            </li>
          ))}
        </ul>
      )}
      {result.objects_left > 0 && (
        <p className="text-muted-foreground text-xs">
          <Trans
            i18nKey="settings.par2_bucket.test.left"
            count={result.objects_left}
            components={{ code: <span className="font-mono" /> }}
          />
        </p>
      )}
    </div>
  );
}
