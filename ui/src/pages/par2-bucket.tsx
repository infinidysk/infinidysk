import { type ReactNode, type Ref, useEffect, useId, useRef, useState } from "react";
import type { TFunction } from "i18next";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { CircleAlert, Info, Loader2, PlugZap, TriangleAlert, Unplug } from "lucide-react";
import { toast } from "sonner";
import { api, body, HttpError, type Schemas } from "../api/client";
import { bytes, millis } from "../format";
import type { MessageKey } from "../i18n";
import { BucketExperimentHint, par2Jobs, useBucketStatus } from "../par2";
import { type BucketGate, keyProblem, sameConnection } from "../par2-bucket";
import { type BucketStatus, bound, bucketKey, detachShown, detachSpace } from "../repair-bucket";
import { MASK, notAPassword, type Settings, usePatchSettings } from "../settings";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Failure, Field, inlineLink, Locked, SettingsPanel, Status, type Tone, Toggle } from "../ui";

type Bucket = Schemas["Par2Bucket"];
type View = Schemas["SettingsView"];
type Estimate = Schemas["BucketEstimate"];

const PATH = "par2_bucket";

const estimateKey = ["par2", "bucket", "estimate"] as const;

/** What turning the bucket on or off, or a SQLite backup, would move. Read from the local catalog only. */
export function useBucketEstimate(enabled: boolean) {
  return useQuery({
    queryKey: estimateKey,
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
 * Settings › Health monitoring › PAR2 storage. The page saves both storage choices and the connection
 * with the rest of the category. `gate` tells it when a connection test must pass first.
 */
export function BucketSettings({
  view,
  draft,
  repairOn,
  gate,
  check,
  locked,
  dirty,
  saveError,
  testRef,
  onChange,
}: {
  view: View;
  draft: Bucket;
  /** PAR2 repair as the page has it, saved or not: its switch is on this page too. */
  repairOn: boolean;
  gate: BucketGate;
  check: Check;
  locked: (path: string) => boolean;
  /** The page has unsaved changes: a detach then leaves turning the bucket off to the user. */
  dirty: boolean;
  /** The last save's error on this field, while the field is as it was saved. */
  saveError: (path: string) => ReactNode;
  testRef: Ref<HTMLButtonElement>;
  onChange: (patch: Partial<Bucket>) => void;
}) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const saved = view.settings.par2_bucket;
  const statusQuery = useBucketStatus();
  const status = statusQuery.data;
  const estimate = useBucketEstimate(true);
  const reconnect = usePatchSettings();
  const state = status?.connection;
  // Unknown until the status loads; the test itself then answers.
  const running = state?.state !== "disabled";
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
      <SettingsPanel title={t("settings.par2_bucket.storage_experimental")}>
        <div className="space-y-3">
          {!running && (
            <Alert>
              <Info />
              <AlertDescription>
                <BucketExperimentHint />
              </AlertDescription>
            </Alert>
          )}
          <Toggle
            id="bucket-enabled"
            label={label(t("settings.par2_bucket.store"), "enabled")}
            hint={
              <>
                {t("settings.par2_bucket.store_hint")}
                {draft.enabled && !repairOn && (
                  <span className="mt-1 block">
                    <Trans
                      i18nKey="settings.par2_bucket.store_needs_par2"
                      components={{ settings_link: <Link className={inlineLink} to="#health-par2" /> }}
                    />
                  </span>
                )}
              </>
            }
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
                !repairOn && (
                  <span className="mt-1 block">
                    <Trans
                      i18nKey="settings.par2_bucket.recovery_enable_par2"
                      components={{ settings_link: <Link className={inlineLink} to="#health-par2" /> }}
                    />
                  </span>
                )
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
        {/* Fetching recovery data is a Maintenance job, not part of these settings. */}
        {status && running && (
          <BucketDetach view={view} status={status} offLocked={fieldLocked("enabled")} dirty={dirty} />
        )}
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
            <Button
              type="button"
              variant="link"
              size="xs"
              onClick={() => {
                set({ access_key_id: "", secret_access_key: "" });
                // This button goes away with the stored keys.
                document.getElementById("bucket-secret")?.focus();
              }}
            >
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
              <span lang={(checkFailure instanceof HttpError && checkFailure.server) || checkFailure instanceof TypeError ? "en" : undefined} className="min-w-0 break-words">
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

type Started = { status: BucketStatus; restoring: boolean };

/** Starts a detach. 200 cleared the binding at once; 202 brings repairs back in the background. */
function useBucketDetach() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (expand: boolean): Promise<Started> => {
      const reply = await api.POST("/api/v1/health/par2/bucket/detach", {
        params: { query: expand ? { expand_repairs: true } : undefined },
      });
      return { status: await body(Promise.resolve(reply)), restoring: reply.response.status === 202 };
    },
    onSuccess: ({ status }) => client.setQueryData(bucketKey, status),
    // A refusal may follow a change made elsewhere, so every outcome rereads the bucket and its counts.
    onSettled: () => {
      void client.invalidateQueries({ queryKey: bucketKey, exact: true });
      void client.invalidateQueries({ queryKey: estimateKey });
      void client.invalidateQueries({ queryKey: ["par2-jobs"] });
    },
  });
}

/**
 * Detaching the bound bucket: the action, the running detach, a stop with its reason, and the end. Progress comes from
 * the server, so it survives a reload. Turning the bucket off afterwards saves only when this tab started the detach,
 * the page has no unsaved changes and no environment variable sets it; otherwise the user turns it off here.
 */
function BucketDetach({ view, status, offLocked, dirty }: { view: View; status: BucketStatus; offLocked: boolean; dirty: boolean }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [open, setOpen] = useState(false);
  const turnOff = usePatchSettings();
  // Only a detach this tab started turns the bucket off by itself; a visit never writes.
  const startedHere = useRef(false);
  const shown = detachShown(status);
  const detach = status.detach;
  const savedOn = view.settings.par2_bucket.enabled;
  const canTurnOff = shown === "detached" && savedOn && !offLocked && !dirty;
  const doTurnOff = () =>
    turnOff.mutate(
      // Only this field, on the revision this page read; a change saved elsewhere since makes the server refuse it.
      { revision: view.revision, changes: { par2_bucket: { enabled: false } } as Partial<Settings> },
      { onSuccess: () => toast.success(t("settings.par2_bucket.detach.turned_off")) },
    );
  // Decided once, when the detach ends: a page that has unsaved changes then never saves later by itself.
  useEffect(() => {
    if (shown !== "detached" && shown !== "failed") return;
    const mine = startedHere.current;
    startedHere.current = false;
    if (mine && shown === "detached" && canTurnOff) doTurnOff();
    // Only the end of the detach runs this; it reads the view of that render.
  }, [shown]);

  const openDialog = () => {
    // The dialog shows a fresh count, local size and quota before it can start.
    void client.invalidateQueries({ queryKey: estimateKey });
    void client.invalidateQueries({ queryKey: ["par2-jobs"] });
    void client.invalidateQueries({ queryKey: ["backups"] });
    setOpen(true);
  };
  const progress =
    detach &&
    t("settings.par2_bucket.detach.progress", { restored: detach.restored, count: detach.articles, size: bytes(detach.get_bytes) });
  const left = detach ? detach.left_indexes + detach.left_recovery_packets : 0;
  // Every child of a settings panel is a padded row, so nothing to show is no row at all.
  if (!shown && !bound(status)) return null;

  return (
    <div className="space-y-3">
      <div aria-live="polite" className="space-y-3">
        {shown === "restoring" && detach && (
          <div className="space-y-1.5 text-sm">
            <div
              role="progressbar"
              aria-label={t("settings.par2_bucket.detach.progress_label")}
              aria-valuemin={0}
              aria-valuemax={Math.max(detach.articles, 1)}
              aria-valuenow={detach.restored + detach.unreadable}
              className="bg-muted h-1.5 overflow-hidden rounded-full"
            >
              <div
                className="bg-primary h-full rounded-full transition-[width]"
                style={{ width: `${detach.articles > 0 ? ((detach.restored + detach.unreadable) / detach.articles) * 100 : 0}%` }}
              />
            </div>
            <p className="tabular-nums">{progress}</p>
            {detach.unreadable > 0 && (
              <p className="text-warning-text text-xs">{t("settings.par2_bucket.detach.unreadable", { count: detach.unreadable })}</p>
            )}
            <p className="text-muted-foreground text-xs">{t("settings.par2_bucket.detach.paused")}</p>
          </div>
        )}
        {shown === "failed" && detach && (
          <Alert>
            <TriangleAlert className="text-warning-text" />
            <AlertTitle>{t("settings.par2_bucket.detach.failed")}</AlertTitle>
            <AlertDescription className="space-y-2">
              {detach.reason && (
                <p lang="en" className="break-words">
                  {detach.reason}
                </p>
              )}
              {detach.articles > 0 && <p className="tabular-nums">{progress}</p>}
              <p>{t("settings.par2_bucket.detach.failed_hint")}</p>
              <Button type="button" variant="outline" size="sm" onClick={openDialog}>
                <Unplug />
                {t("settings.par2_bucket.detach.retry")}
              </Button>
            </AlertDescription>
          </Alert>
        )}
        {shown === "detached" && (
          <div className="space-y-2 text-sm">
            <Status tone="success" className="whitespace-normal">
              {t("settings.par2_bucket.detach.done")}
            </Status>
            {left > 0 && <p className="text-muted-foreground text-xs">{t("settings.par2_bucket.detach.left", { count: left })}</p>}
            {savedOn && (
              <div className="space-y-2">
                <p className="text-muted-foreground text-xs">
                  {offLocked
                    ? t("settings.par2_bucket.detach.turn_off_locked")
                    : dirty
                      ? t("settings.par2_bucket.detach.turn_off_dirty")
                      : t("settings.par2_bucket.detach.turn_off_hint")}
                </p>
                {!offLocked && (
                  <Button type="button" variant="outline" size="sm" disabled={!canTurnOff || turnOff.isPending} onClick={doTurnOff}>
                    {turnOff.isPending && <Loader2 className="animate-spin" />}
                    {t("settings.par2_bucket.detach.turn_off")}
                  </Button>
                )}
                {turnOff.isError && <Failure error={turnOff.error} />}
              </div>
            )}
          </div>
        )}
      </div>
      {bound(status) && shown !== "restoring" && shown !== "failed" && (
        <div className="space-y-1.5">
          <Button type="button" variant="outline" size="sm" onClick={openDialog}>
            <Unplug />
            {t("settings.par2_bucket.detach.button")}
          </Button>
          <p className="text-muted-foreground text-xs">{t("settings.par2_bucket.detach.hint")}</p>
        </div>
      )}
      <DetachDialog
        open={open}
        onOpenChange={setOpen}
        willTurnOff={savedOn && !offLocked && !dirty}
        onStart={(mine) => {
          startedHere.current = mine;
        }}
      />
    </div>
  );
}

/**
 * Confirms a detach with a fresh estimate: what comes back, what it downloads and what local repair storage grows to.
 * Past the normal repair storage the user must agree to grow it. A refusal stays in the dialog, which can retry.
 */
function DetachDialog({
  open,
  onOpenChange,
  willTurnOff,
  onStart,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  /** Whether the end of this detach turns the bucket off in settings. */
  willTurnOff: boolean;
  /** Called with `true` before the request and `false` if it fails, so the end of the detach knows this tab began it. */
  onStart: (mine: boolean) => void;
}) {
  const { t } = useTranslation();
  const id = useId();
  const [expand, setExpand] = useState(false);
  const detach = useBucketDetach();
  const estimate = useBucketEstimate(open);
  const jobs = useQuery({ queryKey: ["par2-jobs"], queryFn: par2Jobs, enabled: open });
  const quota = useQuery({
    queryKey: ["backups"],
    queryFn: () => body(api.GET("/api/v1/backups")),
    enabled: open,
    select: (v) => v.repair_quota_bytes,
  });
  const close = () => {
    setExpand(false);
    detach.reset();
    onOpenChange(false);
  };
  const fetching = estimate.isFetching || jobs.isFetching || quota.isFetching;
  const only = estimate.data?.bucket_only;
  // An unreadable repair storage size leaves `total` unknown; the server still checks before it starts.
  const space = only && quota.data != null ? detachSpace(only.local_bytes, jobs.data?.storage_used_bytes, quota.data) : undefined;
  const offerExpand = !!only && only.articles > 0 && space?.over !== false;
  const left = jobs.data?.bucket ? jobs.data.bucket.indexes.objects + jobs.data.bucket.recovery.objects : 0;
  // A failed reread blocks even with older numbers cached: the confirmation shows only a fresh cost.
  const failure = estimate.error ?? jobs.error ?? quota.error;
  const blocked = fetching || !!failure || !only || quota.data == null || (space?.over === true && !expand) || detach.isPending;
  const normal = quota.data != null ? bytes(quota.data) : "";

  return (
    <Dialog open={open} onOpenChange={(next) => !next && !detach.isPending && close()}>
      <DialogContent className="sm:max-w-md">
        <DialogHeader>
          <DialogTitle>{t("settings.par2_bucket.detach.title")}</DialogTitle>
          <DialogDescription>{t("settings.par2_bucket.detach.description")}</DialogDescription>
        </DialogHeader>
        <div className="space-y-3 text-sm">
          {failure ? (
            <Failure error={failure} />
          ) : !only || !space || fetching ? (
            <p className="text-muted-foreground flex items-center gap-2">
              <Loader2 className="size-4 animate-spin" />
              {t("settings.par2_bucket.detach.checking")}
            </p>
          ) : only.articles === 0 ? (
            <p>{t("settings.par2_bucket.detach.none")}</p>
          ) : (
            <>
              <p>
                {t("settings.par2_bucket.detach.restore", {
                  count: only.articles,
                  download: bytes(only.get_bytes),
                  size: bytes(only.local_bytes),
                })}
              </p>
              {space.total != null && (
                <p>{t("settings.par2_bucket.detach.grows", { size: bytes(space.total), quota: normal })}</p>
              )}
              <p>{t("settings.par2_bucket.detach.pause")}</p>
            </>
          )}
          {!failure && only && space && !fetching && (
            <>
              {left > 0 && <p className="text-muted-foreground">{t("settings.par2_bucket.detach.left", { count: left })}</p>}
              <p className="text-muted-foreground">
                {willTurnOff ? t("settings.par2_bucket.detach.then_off") : t("settings.par2_bucket.detach.then_choose")}
              </p>
              {offerExpand && (
                <label htmlFor={id} className="flex items-start gap-2">
                  <Checkbox
                    id={id}
                    className="mt-0.5"
                    disabled={detach.isPending}
                    checked={expand}
                    onCheckedChange={(v) => setExpand(v === true)}
                  />
                  <span>
                    {space.total != null
                      ? t("settings.par2_bucket.detach.expand", { size: bytes(space.total), quota: normal })
                      : t("settings.par2_bucket.detach.expand_unknown", { quota: normal })}
                  </span>
                </label>
              )}
            </>
          )}
          {detach.isError && <Failure error={detach.error} />}
        </div>
        <DialogFooter>
          <Button variant="outline" disabled={detach.isPending} onClick={close}>
            {t("common.cancel")}
          </Button>
          <Button
            disabled={blocked}
            onClick={() => {
              onStart(true);
              detach.mutate(offerExpand && expand, {
                onSuccess: ({ restoring }) => {
                  toast.success(restoring ? t("settings.par2_bucket.detach.started") : t("settings.par2_bucket.detach.done_toast"));
                  close();
                },
                onError: () => onStart(false),
              });
            }}
          >
            {detach.isPending ? <Loader2 className="animate-spin" /> : <Unplug />}
            {detach.isPending ? t("settings.par2_bucket.detach.detaching") : t("settings.par2_bucket.detach.confirm")}
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
