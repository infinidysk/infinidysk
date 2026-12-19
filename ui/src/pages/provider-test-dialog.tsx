import { useMutation, useQuery, useQueryClient, type QueryClient } from "@tanstack/react-query";
import { type FormEvent, type ReactNode, useEffect, useRef, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { CircleAlert, Info, Loader2, TriangleAlert } from "lucide-react";
import { toast } from "sonner";
import { api, body, type Schemas } from "../api/client";
import { bytes, millis, mbps, num, seconds, typedBytes } from "../format";
import type { MessageKey } from "../i18n";
import {
  active,
  afterStart,
  type Job,
  type Preview,
  type Rate,
  type Run,
  type RunState,
  shownEstimate,
  shownRate,
  stopOnClose,
  submittedBudget,
  suggestedBudgetMb,
  timedPercent,
  type Track,
  type View,
  viewOf,
  watching,
} from "../speed-test";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { cn } from "@/lib/utils";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Field, InfoTip, Loading, Status, type Tone } from "../ui";

export const PROVIDER_TESTS = ["provider-tests"];

/** The test status, read every second while a job is active or `poll` asks. */
export function useProviderTests(poll?: (data: Schemas["TestStatus"] | undefined, updatedAt: number) => boolean) {
  return useQuery({
    queryKey: PROVIDER_TESTS,
    queryFn: () => body(api.GET("/api/v1/provider-tests")),
    refetchInterval: (query) =>
      active(query.state.data?.job?.state) || poll?.(query.state.data, query.state.dataUpdatedAt) ? 1000 : false,
  });
}

/** A speed test of one provider to set up, or a job to show again. */
export type TestTarget = { view: false; id: string; name: string; enabled: boolean } | { view: true; job: string };

/** Stops job `id` and nothing else. */
async function stopJob(client: QueryClient, id: string) {
  await body(api.DELETE("/api/v1/provider-tests/{id}", { params: { path: { id } } }));
  await client.invalidateQueries({ queryKey: PROVIDER_TESTS });
}

const stateTones: Record<RunState, Tone> = {
  pending: "muted",
  running: "primary",
  stopping: "warning",
  done: "success",
  failed: "destructive",
  cancelled: "warning",
};

const stateLabels: Record<RunState, MessageKey> = {
  pending: "providers.test.state.pending",
  running: "providers.test.state.running",
  stopping: "providers.test.state.stopping",
  done: "providers.test.state.done",
  failed: "providers.test.state.failed",
  cancelled: "providers.test.state.cancelled",
};

const phaseLabels: Record<Schemas["TestPhase"], MessageKey> = {
  preparing: "providers.test.phase.preparing",
  waiting: "providers.test.phase.waiting",
  opening: "providers.test.phase.opening",
  warming_up: "providers.test.phase.warming_up",
  measuring: "providers.test.phase.measuring",
  cleaning_up: "providers.test.phase.cleaning_up",
};

const reasonLabels: Record<Schemas["TestReason"], MessageKey> = {
  cancelled: "providers.test.reason.cancelled",
  shutdown: "providers.test.reason.shutdown",
  settings_changed: "providers.test.reason.settings_changed",
  playback: "providers.test.reason.playback",
  busy: "providers.test.reason.busy",
  time_limit: "providers.test.reason.time_limit",
  test_nzb: "providers.test.reason.test_nzb",
  connect: "providers.test.reason.connect",
  budget: "providers.test.reason.budget_full",
  quota: "providers.test.reason.quota_no_room",
  article_missing: "providers.test.reason.article_missing",
  invalid_reply: "providers.test.reason.invalid_reply",
  connection_lost: "providers.test.reason.connection_lost",
  incomplete: "providers.test.reason.incomplete",
  idle_connections: "providers.test.reason.idle_connections",
  no_progress: "providers.test.reason.no_progress",
  internal: "providers.test.reason.internal",
};

const rateLabels: Record<Rate["kind"], MessageKey> = {
  warming: "providers.test.rate_warming",
  window: "providers.test.rate_window",
  checking: "providers.test.rate_checking",
  result: "providers.test.rate_result",
  none: "providers.test.rate_none",
};

/** Stops the user or the app asked for; the rest are failures. */
const stops = new Set<Schemas["TestReason"]>(["cancelled", "shutdown", "settings_changed", "playback"]);

const warningLabels: Record<Schemas["TestWarning"], MessageKey> = {
  reduced_capacity: "providers.test.warning.reduced_capacity",
  single_connection: "providers.test.warning.single_connection",
  permits_limited: "providers.test.warning.permits_limited",
  stalls: "providers.test.warning.wire_stalls",
  repeated_articles: "providers.test.warning.repeated_articles",
  cleanup_unverified: "providers.test.warning.cleanup_unverified",
  not_stored: "providers.test.warning.not_stored",
};

/**
 * Sets up a speed test of one provider, starts it only on Start, then follows that one job through its end. Closing
 * stops the followed job, never another one.
 */
export function ProviderTestDialog({ target, onClose }: { target: TestTarget | null; onClose: () => void }) {
  // A new session per opening, so no choice from another provider or an earlier opening carries over.
  return target && <Session key={target.view ? `job:${target.job}` : `draft:${target.id}`} target={target} onClose={onClose} />;
}

function Session({ target, onClose }: { target: TestTarget; onClose: () => void }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [track, setTrack] = useState<Track>(target.view ? { kind: "job", id: target.job, since: 0 } : { kind: "draft" });
  const session = useRef<{ closed: boolean; stopId: string | null }>({ closed: false, stopId: null });
  const [openedAt] = useState(Date.now);
  const tests = useProviderTests((data, updatedAt) =>
    watching(track, track.kind === "job" ? viewOf(data, updatedAt, track.id, track.since) : null),
  );
  const view: View | null = track.kind === "job" ? viewOf(tests.data, tests.dataUpdatedAt, track.id, track.since) : null;
  const [startError, setStartError] = useState<Error | null>(null);
  const stop = useMutation({ mutationFn: (id: string) => stopJob(client, id) });

  useEffect(() => {
    if (track.kind === "job") session.current.stopId = stopOnClose(track, view);
  }, [track, view]);

  // Both closing the dialog and leaving the page unmount this session.
  useEffect(() => {
    const current = session.current;
    current.closed = false;
    return () => {
      current.closed = true;
      // Strict Mode immediately mounts the same session again. Only stop on a real unmount.
      queueMicrotask(() => {
        if (current.closed && current.stopId) {
          stopJob(client, current.stopId).catch((error: Error) => toast.error(<StopFailed error={error} />));
        }
      });
    };
  }, [client]);

  // The preview as the server sees it now, not as the page last read it.
  useEffect(() => {
    if (!target.view) void client.invalidateQueries({ queryKey: PROVIDER_TESTS });
  }, [client, target.view]);

  const start = async (request: Schemas["SpeedTestRequest"]) => {
    if (target.view) return;
    setStartError(null);
    setTrack({ kind: "starting" });
    try {
      const { id } = await body(api.POST("/api/v1/providers/{id}/speed-test", { params: { path: { id: target.id } }, body: request }));
      const next = afterStart(session.current.closed, id, Date.now());
      if ("stop" in next) {
        // Closed during the start: stop the job it created and nothing else.
        stopJob(client, next.stop).catch((error: Error) => toast.error(<StopFailed error={error} />));
        return;
      }
      // Leaving before the next render must also stop this job.
      session.current.stopId = id;
      setTrack(next.follow);
      // Drops a read sent before the start, so the dialog waits for its own job.
      void client.invalidateQueries({ queryKey: PROVIDER_TESTS });
    } catch (error) {
      if (session.current.closed) return;
      setTrack({ kind: "draft" });
      setStartError(error as Error);
      // A stale revision, consent or quota refusal: show what the server has now.
      void client.invalidateQueries({ queryKey: PROVIDER_TESTS });
    }
  };

  const close = () => {
    session.current.closed = true;
    onClose();
  };

  const job = view?.kind === "job" ? view.job : null;
  const run = job?.providers[0];
  const name = target.view ? run?.name : target.name;
  const drafting = track.kind === "draft" || track.kind === "starting";
  const live = track.kind === "job" && (view?.kind === "waiting" || active(job?.state));
  const stopping = job?.state === "stopping" || (stop.isPending && stop.variables === (track.kind === "job" ? track.id : ""));
  const preview = !target.view ? tests.data?.previews[target.id] : undefined;
  const fresh = tests.dataUpdatedAt >= openedAt;
  const route = drafting ? (fresh ? preview?.route : undefined) : job?.route;

  return (
    <Dialog open onOpenChange={(open) => !open && close()}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>{name ? t("providers.test.title_speed_named", { name }) : t("providers.test.title_speed")}</DialogTitle>
          <DialogDescription>{t("providers.test.description_window")}</DialogDescription>
        </DialogHeader>
        {route === "socks5" && (
          <Alert>
            <Info />
            <AlertDescription>{t("providers.test.proxied")}</AlertDescription>
          </Alert>
        )}
        {tests.isError && <ServerError error={tests.error} />}
        {drafting && !target.view ? (
          !fresh ? (
            tests.isError ? (
              <DialogFooter>
                <Button onClick={close}>{t("common.close")}</Button>
              </DialogFooter>
            ) : (
              <Loading />
            )
          ) : preview ? (
            <Draft
              key={preview.revision}
              preview={preview}
              enabled={target.enabled}
              starting={track.kind === "starting"}
              error={startError}
              onStart={(request) => void start(request)}
              onEdit={() => setStartError(null)}
              onCancel={close}
            />
          ) : (
            <>
              <Alert variant="destructive">
                <TriangleAlert />
                <AlertDescription>{t("providers.test.no_preview")}</AlertDescription>
              </Alert>
              <DialogFooter>
                <Button onClick={close}>{t("common.close")}</Button>
              </DialogFooter>
            </>
          )
        ) : (
          <>
            {view?.kind === "gone" ? (
              <Alert>
                <Info />
                <AlertDescription>{t("providers.test.gone")}</AlertDescription>
              </Alert>
            ) : !job || !run ? (
              <p className="text-muted-foreground flex items-center gap-2" role="status">
                <Loader2 className="size-4 animate-spin" aria-hidden />
                {t("providers.test.starting")}
              </p>
            ) : (
              <RunView job={job} run={run} kept={tests.data?.speeds[run.provider_id] !== undefined} />
            )}
            {stop.isError && <ServerError error={stop.error} />}
            <DialogFooter>
              {live && track.kind === "job" ? (
                <Button variant="outline" disabled={stopping} onClick={() => stop.mutate(track.id)}>
                  {stopping && <Loader2 className="animate-spin" />}
                  {stopping ? t("providers.test.stopping") : t("providers.test.stop")}
                </Button>
              ) : (
                <Button onClick={close}>{t("common.close")}</Button>
              )}
            </DialogFooter>
          </>
        )}
      </DialogContent>
    </Dialog>
  );
}

/** A failed request; the message is the server's English text. */
function ServerError({ error }: { error: Error }) {
  return (
    <Alert variant="destructive">
      <CircleAlert />
      <AlertDescription lang="en" className="break-words">
        {error.message}
      </AlertDescription>
    </Alert>
  );
}

/** The toast for a stop that failed after the dialog closed. */
function StopFailed({ error }: { error: Error }) {
  return <Trans i18nKey="providers.test.stop_failed" values={{ error: error.message }} components={{ error: <span lang="en" /> }} />;
}

/** One line of the preview: a label and its value. */
function Fact({ label, tip, children }: { label: string; tip?: ReactNode; children: ReactNode }) {
  return (
    <div className="flex items-baseline justify-between gap-3 px-3 py-2">
      <dt className="text-muted-foreground flex items-center gap-1.5">
        {label}
        {tip && <InfoTip label={label}>{tip}</InfoTip>}
      </dt>
      <dd className="text-right tabular-nums">{children}</dd>
    </div>
  );
}

/**
 * What the test would run under, the budget and the choices a start needs. Keyed by the preview revision, so a
 * settings change clears the consent and the limit choice the user gave for the old settings.
 */
function Draft({
  preview,
  enabled,
  starting,
  error,
  onStart,
  onEdit,
  onCancel,
}: {
  preview: Preview;
  enabled: boolean;
  starting: boolean;
  error: Error | null;
  onStart: (request: Schemas["SpeedTestRequest"]) => void;
  /** A changed input clears the last start's error. */
  onEdit: () => void;
  onCancel: () => void;
}) {
  const { t } = useTranslation();
  const [budget, setBudget] = useState("");
  const [ignoreLimit, setIgnoreLimit] = useState(false);
  const [allowBlock, setAllowBlock] = useState(false);
  const edit =
    <T,>(set: (value: T) => void) =>
    (value: T) => {
      set(value);
      onEdit();
    };
  const [checked, setChecked] = useState(false);
  const budgetBytes = typedBytes(budget, 6);
  const budgetValid = budgetBytes !== undefined && budgetBytes > 0;
  const consentMissing = preview.block_consent_required && !allowBlock;
  const remaining = preview.remaining_quota_bytes;
  const usedUp = remaining === 0;
  const quotaTooLow = remaining != null && remaining > 0 && remaining <= preview.in_flight_bytes;
  const budgetTooLow = !quotaTooLow && budgetValid && submittedBudget(budgetBytes, remaining) <= preview.in_flight_bytes;
  const estimate = shownEstimate(preview, ignoreLimit);
  const limited = preview.limit_mb_per_s != null;
  const placeholderMb = String(suggestedBudgetMb(preview, ignoreLimit));

  const submit = (event: FormEvent) => {
    event.preventDefault();
    setChecked(true);
    if (!budgetValid || consentMissing || usedUp || starting) return;
    onStart({
      budget_bytes: submittedBudget(budgetBytes, remaining),
      allow_block: preview.block_consent_required && allowBlock,
      ignore_download_limit: limited && ignoreLimit,
      revision: preview.revision,
    });
  };

  return (
    <form className="space-y-4" onSubmit={submit} noValidate>
      {!enabled && <p className="text-muted-foreground text-xs">{t("providers.test.disabled_provider")}</p>}
      <dl className="divide-y rounded-md border text-sm">
        <Fact label={t("providers.test.route")}>
          {preview.route === "socks5" ? t("providers.test.via_socks5") : t("providers.test.direct")}
        </Fact>
        <Fact label={t("providers.test.limit")}>
          {!limited
            ? t("providers.test.no_limit")
            : ignoreLimit
              ? t("providers.test.limit_ignored", { rate: mbps(preview.limit_mb_per_s ?? 0, 0) })
              : mbps(preview.limit_mb_per_s ?? 0, 0)}
        </Fact>
        <Fact label={t("providers.test.remaining_quota")} tip={t("providers.test.remaining_quota_tip")}>
          {remaining == null ? t("providers.test.no_quota") : bytes(remaining)}
        </Fact>
        <Fact
          label={t("providers.test.in_flight")}
          tip={t("providers.test.in_flight_floor_tip", {
            count: preview.tested_connections,
            depth: preview.depth,
          })}
        >
          {t("providers.test.up_to", { size: bytes(preview.in_flight_bytes) })}
        </Fact>
        <Fact label={t("providers.test.estimate")} tip={t("providers.test.estimate_download_tip")}>
          {estimate != null
            ? t("providers.test.estimate_about", { size: bytes(estimate) })
            : ignoreLimit && limited
              ? t("providers.test.estimate_unknown_unlimited")
              : t("providers.test.estimate_unknown_comparable")}
        </Fact>
      </dl>
      {usedUp && (
        <Alert variant="destructive">
          <TriangleAlert />
          <AlertDescription>{t("providers.test.quota_used_up")}</AlertDescription>
        </Alert>
      )}
      {quotaTooLow && (
        <Alert>
          <TriangleAlert className="text-warning-text" />
          <AlertDescription>
            {t("providers.test.quota_below_in_flight", {
              quota: bytes(remaining),
              size: bytes(preview.in_flight_bytes),
              count: preview.tested_connections,
              depth: preview.depth,
            })}
          </AlertDescription>
        </Alert>
      )}
      <Field
        id="speed-budget"
        label={t("providers.test.budget")}
        error={checked && !budgetValid ? t("providers.test.budget_invalid") : undefined}
        hint={
          <>
            <span className="block">
              {budgetValid ? t("providers.test.budget_at_most", { count: budgetBytes }) : t("providers.test.budget_reserve_hint")}
            </span>
            {budgetValid && remaining != null && remaining > 0 && budgetBytes > remaining && (
              <span className="block">{t("providers.test.budget_held", { size: bytes(remaining) })}</span>
            )}
          </>
        }
      >
        <div className="flex items-center gap-2">
          <Input
            id="speed-budget"
            className="w-40"
            inputMode="decimal"
            autoComplete="off"
            required
            placeholder={placeholderMb}
            value={budget}
            onChange={(e) => edit(setBudget)(e.target.value)}
          />
          {/* A unit symbol, the same in every language. i18next-instrument-ignore-next-line */}
          <span className="text-muted-foreground">MB</span>
        </div>
      </Field>
      {budgetTooLow && (
        <Alert>
          <TriangleAlert className="text-warning-text" />
          <AlertDescription>
            {t("providers.test.budget_below_in_flight", {
              size: bytes(preview.in_flight_bytes),
              count: preview.tested_connections,
              depth: preview.depth,
            })}
          </AlertDescription>
        </Alert>
      )}
      {limited && (
        <Choice
          id="speed-ignore-limit"
          label={t("providers.test.ignore_limit")}
          hint={t("providers.test.ignore_limit_hint")}
          checked={ignoreLimit}
          onChange={edit(setIgnoreLimit)}
        />
      )}
      {preview.block_consent_required && (
        <Choice
          id="speed-allow-block"
          label={t("providers.test.allow_block")}
          hint={t("providers.test.allow_block_hint")}
          error={checked && consentMissing ? t("providers.test.allow_block_required") : undefined}
          checked={allowBlock}
          onChange={edit(setAllowBlock)}
        />
      )}
      {error && <ServerError error={error} />}
      <DialogFooter>
        <Button type="button" variant="outline" onClick={onCancel}>
          {/* Closing during the start stops the job the start creates. */}
          {t("common.cancel")}
        </Button>
        <Button type="submit" disabled={starting || usedUp}>
          {starting && <Loader2 className="animate-spin" />}
          {starting ? t("providers.test.starting") : t("providers.test.start_speed")}
        </Button>
      </DialogFooter>
    </form>
  );
}

/** A checkbox with its label, hint and error, linked for screen readers. */
function Choice({
  id,
  label,
  hint,
  error,
  checked,
  onChange,
}: {
  id: string;
  label: string;
  hint: string;
  error?: string;
  checked: boolean;
  onChange: (checked: boolean) => void;
}) {
  return (
    <div className="flex items-start gap-3">
      <Checkbox
        id={id}
        className="mt-0.5"
        aria-describedby={error ? `${id}-hint ${id}-error` : `${id}-hint`}
        aria-invalid={error ? true : undefined}
        checked={checked}
        onCheckedChange={(on) => onChange(on === true)}
      />
      <div className="space-y-0.5">
        <Label htmlFor={id}>{label}</Label>
        <p id={`${id}-hint`} className="text-muted-foreground text-xs">
          {hint}
        </p>
        {error && (
          <p id={`${id}-error`} className="text-destructive text-xs">
            {error}
          </p>
        )}
      </div>
    </div>
  );
}

/** The followed run: live progress while it runs, then its result. `kept`: an earlier speed is stored. */
function RunView({ job, run, kept }: { job: Job; run: Run; kept: boolean }) {
  const { t } = useTranslation();
  const s = run.sample;
  const running = active(run.state);
  const rate = shownRate(run);
  const rateValue = rate?.kind === "window" || rate?.kind === "result" ? rate.mb_per_s : null;
  const percent = running ? timedPercent(s) : undefined;
  const now =
    run.state === "pending" && !run.phase
      ? t("providers.test.phase.queued")
      : run.phase
        ? t(phaseLabels[run.phase])
        : t(stateLabels[run.state]);
  const problem = run.error;
  return (
    <div className="space-y-3">
      <div className="flex items-center justify-between gap-3">
        {/* Announced as the test moves on; the numbers below change every second and stay quiet. */}
        <p className="text-muted-foreground min-w-0 truncate text-sm" role="status">
          {running ? now : <span className="sr-only">{t(stateLabels[run.state])}</span>}
        </p>
        <Status tone={stateTones[run.state]}>{t(stateLabels[run.state])}</Status>
      </div>
      {rate && (
        <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
          <span className={cn("font-mono text-2xl font-medium tabular-nums", rateValue == null && "text-muted-foreground")}>
            {rateValue != null ? mbps(rateValue) : "–"}
          </span>
          <span className="text-muted-foreground inline-flex items-center gap-1.5 text-xs">
            {t(rateLabels[rate.kind])}
            <InfoTip label={t(rateLabels[rate.kind])}>{t("providers.test.rate_tip")}</InfoTip>
          </span>
        </div>
      )}
      {running && s && (
        <div
          className="bg-muted h-1.5 overflow-hidden rounded-full"
          role="progressbar"
          aria-label={t("providers.test.progress")}
          aria-valuemin={0}
          aria-valuemax={100}
          aria-valuenow={percent}
        >
          <div className="bg-primary h-full transition-[width]" style={{ width: `${percent ?? 0}%` }} />
        </div>
      )}
      <p className="text-muted-foreground text-xs tabular-nums">
        {/* Separate details, joined as everywhere else (DESIGN.md › Copywriting). */}
        {[
          t("providers.test.received", { size: bytes(run.received_bytes), budget: bytes(job.budget_bytes) }),
          s && t("providers.test.elapsed", { time: seconds(s.elapsed_ms, 0) }),
          s && t("providers.test.depth", { depth: s.depth }),
          job.route === "socks5" ? t("providers.test.via_socks5") : t("providers.test.direct"),
          job.ignore_download_limit
            ? t("providers.test.limit_ignored_run")
            : job.limit_mb_per_s != null
              ? t("providers.test.limited_to", { rate: mbps(job.limit_mb_per_s, 0) })
              : t("providers.test.no_limit"),
        ]
          .filter(Boolean)
          .join(" · ")}
      </p>
      <Connections run={run} />
      {run.limit_evidence && run.limit_evidence.kind !== "none" && <Evidence evidence={run.limit_evidence} />}
      {s && (s.stalls > 0 || s.repeats > 0 || s.longest_silence_ms != null) && (
        <p className="text-muted-foreground flex items-center gap-1.5 text-xs tabular-nums">
          <span>
            {[
              s.stalls > 0 && t("providers.test.stall_count", { count: s.stalls }),
              s.repeats > 0 && t("providers.test.repeats", { count: s.repeats }),
              s.longest_silence_ms != null && t("providers.test.longest_silence", { time: millis(s.longest_silence_ms) }),
            ]
              .filter(Boolean)
              .join(" · ")}
          </span>
          <InfoTip label={t("providers.test.stalls_title")}>{t("providers.test.stalls_tip")}</InfoTip>
        </p>
      )}
      {s && !running && (s.status_wait || s.body) && <Timings sample={s} />}
      {problem && (
        <Alert variant={stops.has(problem.reason) ? "default" : "destructive"}>
          {stops.has(problem.reason) ? <Info /> : <TriangleAlert />}
          <AlertDescription>
            <p>{t(reasonLabels[problem.reason])}</p>
            <p lang="en" className="font-mono text-xs break-words">
              {problem.detail}
            </p>
          </AlertDescription>
        </Alert>
      )}
      {run.warnings.length > 0 && (
        <ul className="space-y-1 text-xs">
          {run.warnings.map((w) => (
            <li key={w} className="flex items-start gap-2">
              <TriangleAlert className="text-warning-text mt-px size-3.5 shrink-0" aria-hidden />
              {t(warningLabels[w])}
            </li>
          ))}
        </ul>
      )}
      {!running && (
        <p className="text-sm">
          {run.saved ? t("providers.test.saved") : kept ? t("providers.test.not_saved") : t("providers.test.not_saved_none")}
        </p>
      )}
    </div>
  );
}

type Count = "configured_connections" | "peak_open_connections" | "reserved_connections" | "tested_connections" | "sustained_connections";

const counts: Count[] = ["configured_connections", "peak_open_connections", "reserved_connections", "tested_connections", "sustained_connections"];

const countLabels: Record<Count, MessageKey> = {
  configured_connections: "providers.test.count.configured",
  peak_open_connections: "providers.test.count.peak_open",
  reserved_connections: "providers.test.count.reserved",
  tested_connections: "providers.test.count.tested",
  sustained_connections: "providers.test.count.sustained",
};

/** The connection counts as measured; a count not known yet shows "–", never the configured one. */
function Connections({ run }: { run: Run }) {
  const { t } = useTranslation();
  const tiles = counts.map((key) => [key, run[key]] as const);
  return (
    <div className="space-y-1.5">
      <p className="text-muted-foreground flex items-center gap-1.5 text-xs font-medium tracking-wide uppercase">
        {t("providers.test.count.title")}
        <InfoTip label={t("providers.test.count.title")}>{t("providers.test.count.tip")}</InfoTip>
      </p>
      <dl className="bg-border grid grid-cols-2 gap-px overflow-hidden rounded-lg border sm:grid-cols-5">
        {tiles.map(([key, value]) => (
          <div key={key} className="bg-popover p-2 last:col-span-2 sm:last:col-span-1">
            <dt className="text-muted-foreground text-xs">{t(countLabels[key])}</dt>
            <dd className="font-mono tabular-nums">{value != null ? num(value) : "–"}</dd>
          </div>
        ))}
      </dl>
    </div>
  );
}

/** What opening the connections showed. Evidence of a refusal, never a found account limit. */
function Evidence({ evidence }: { evidence: Schemas["LimitEvidence"] }) {
  const { t } = useTranslation();
  return (
    <div className="space-y-0.5 text-xs">
      <p>{evidence.kind === "explicit" ? t("providers.test.evidence.explicit") : t("providers.test.evidence.suspected")}</p>
      {(evidence.stage || evidence.reason) && (
        <p lang="en" className="text-muted-foreground font-mono break-words">
          {[evidence.stage, evidence.reason].filter(Boolean).join(" · ")}
        </p>
      )}
    </div>
  );
}

function Timings({ sample }: { sample: Schemas["Sample"] }) {
  const { t } = useTranslation();
  const line = (p: Schemas["TestPercentiles"]) =>
    t("providers.test.percentiles", { p50: millis(p.p50), p90: millis(p.p90), p99: millis(p.p99) });
  const label = (name: string, tip: string) => (
    <dt className="text-muted-foreground inline-flex items-center gap-1.5">
      {name}
      <InfoTip label={name}>{tip}</InfoTip>
    </dt>
  );
  return (
    <dl className="grid grid-cols-[auto_1fr] items-center gap-x-3 gap-y-0.5 text-xs tabular-nums">
      {sample.status_wait && (
        <>
          {label(t("providers.test.status_wait"), t("providers.test.status_wait_tip"))}
          <dd>{line(sample.status_wait)}</dd>
        </>
      )}
      {sample.body && (
        <>
          {label(t("providers.test.body_time"), t("providers.test.body_time_tip"))}
          <dd>{line(sample.body)}</dd>
        </>
      )}
    </dl>
  );
}
