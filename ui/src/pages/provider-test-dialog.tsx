import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Info, Loader2 } from "lucide-react";
import { api, body, type Schemas } from "../api/client";
import { bytes, duration, mbps, seconds } from "../format";
import type { MessageKey } from "../i18n";
import { useSettings } from "../settings";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { cn } from "@/lib/utils";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Failure, Status, type Tone } from "../ui";

type Job = Schemas["Job"];
type Run = Schemas["Run"];

const KEY = ["provider-tests"];

export function useProviderTests() {
  return useQuery({
    queryKey: KEY,
    queryFn: () => body(api.GET("/api/v1/provider-tests")),
    refetchInterval: (query) => (query.state.data?.job?.state === "running" ? 1000 : false),
  });
}

/** A speed test of one provider to start, or `view` to show the running test. */
export type TestTarget = { view: false; id: string; name: string } | { view: true };

/** Starts a speed test of one provider. It changes no settings. */
function useStartTest() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => body(api.POST("/api/v1/providers/{id}/speed-test", { params: { path: { id } } })),
    onSuccess: () => client.invalidateQueries({ queryKey: KEY }),
  });
}

const stateTones: Record<Run["state"], Tone> = {
  pending: "muted",
  running: "primary",
  done: "success",
  failed: "destructive",
  cancelled: "warning",
};

const stateLabels: Record<Run["state"], MessageKey> = {
  pending: "providers.test.state.pending",
  running: "providers.test.state.running",
  done: "providers.test.state.done",
  failed: "providers.test.state.failed",
  cancelled: "providers.test.state.cancelled",
};

/** Explains a provider test, starts it, then shows progress and results; closing it stops a running test. */
export function ProviderTestDialog({ target, onClose }: { target: TestTarget | null; onClose: () => void }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const tests = useProviderTests();
  const start = useStartTest();
  const cancel = useMutation({
    mutationFn: () => body(api.DELETE("/api/v1/provider-tests")),
    onSuccess: () => client.invalidateQueries({ queryKey: KEY }),
  });
  // The test to start, until it has started.
  const draft = target !== null && !target.view && !start.isSuccess ? target : null;
  const job = draft ? null : (tests.data?.job ?? null);
  const running = job?.state === "running";
  // Before the start, the saved route; then the one the job runs on.
  const settings = useSettings();
  const proxied = draft ? !!settings.data?.settings.network.provider_proxy.enabled : job?.route === "socks5";

  const close = () => {
    if (running) cancel.mutate();
    start.reset();
    onClose();
  };

  return (
    <Dialog open={target !== null} onOpenChange={(next) => !next && close()}>
      <DialogContent className="sm:max-w-lg">
        <DialogHeader>
          <DialogTitle>
            {draft?.name ? t("providers.test.title_speed_named", { name: draft.name }) : t("providers.test.title_speed")}
          </DialogTitle>
          <DialogDescription>{t("providers.test.description_speed")}</DialogDescription>
        </DialogHeader>
        {proxied && (
          <Alert>
            <Info />
            <AlertDescription>{t("providers.test.proxied")}</AlertDescription>
          </Alert>
        )}
        {tests.isError && <Failure error={tests.error} />}
        {draft ? null : !job ? (
          <div className="text-muted-foreground flex items-center gap-2">
            <Loader2 className="size-4 animate-spin" />
            {t("providers.test.starting")}
          </div>
        ) : (
          <ul className="space-y-4">
            {job.providers.map((run) => (
              <RunView key={run.provider_id} job={job} run={run} />
            ))}
          </ul>
        )}
        {start.isError && <Failure error={start.error} />}
        {cancel.isError && <Failure error={cancel.error} />}
        <DialogFooter>
          {draft ? (
            <>
              <Button variant="outline" onClick={close}>
                {t("common.cancel")}
              </Button>
              <Button disabled={start.isPending} onClick={() => start.mutate(draft.id)}>
                {start.isPending && <Loader2 className="animate-spin" />}
                {t("providers.test.start_speed")}
              </Button>
            </>
          ) : running ? (
            <Button variant="outline" disabled={cancel.isPending} onClick={() => cancel.mutate()}>
              {t("providers.test.stop")}
            </Button>
          ) : (
            <Button onClick={close}>{t("common.close")}</Button>
          )}
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function RunView({ job, run }: { job: Job; run: Run }) {
  const { t } = useTranslation();
  return (
    <li className="space-y-2">
      <div className="flex items-center justify-between gap-3">
        <span className="truncate font-medium">{run.name}</span>
        <Status tone={stateTones[run.state]}>{t(stateLabels[run.state])}</Status>
      </div>
      <p lang="en" className="text-muted-foreground min-h-4 text-xs" aria-live="polite">
        {run.phase}
      </p>
      <SpeedResult run={run} route={job.route} />
      {run.error && (
        <p lang="en" className="text-destructive text-sm">
          {run.error}
        </p>
      )}
    </li>
  );
}

function SpeedResult({ run, route }: { run: Run; route: Job["route"] }) {
  const { t } = useTranslation();
  const s = run.sample;
  if (!s) return null;
  const left = Math.max(0, Math.ceil((s.duration_ms - s.elapsed_ms) / 1000));
  return (
    <div className="flex flex-wrap items-baseline gap-x-4 gap-y-1">
      <span className={cn("font-mono text-lg font-medium tabular-nums", s.warming && "text-muted-foreground")}>{mbps(s.mb_per_s)}</span>
      <span className="text-muted-foreground text-xs tabular-nums">
        {/* Separate details, joined as everywhere else (DESIGN.md › Copywriting). */}
        {[
          route === "socks5" ? t("providers.test.via_socks5") : t("providers.test.direct"),
          t("providers.test.downloaded", { size: bytes(s.bytes), time: seconds(s.elapsed_ms, 0) }),
          t("providers.connections_depth", { count: run.connections, depth: s.depth }),
          s.failed > 0 && t("providers.test.failed", { count: s.failed }),
          run.state === "running" && (s.warming ? t("providers.test.warming") : t("providers.test.left", { time: duration(left) })),
        ]
          .filter(Boolean)
          .join(" · ")}
      </span>
    </div>
  );
}
