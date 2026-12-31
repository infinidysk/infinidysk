import { Loader2, RefreshCw, Unplug } from "lucide-react";
import { useState } from "react";
import { useTranslation } from "react-i18next";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { HttpError } from "./api/client";
import { PROBE_MS, useConnection, useExpectedRestart } from "./connection";
import { fixed, lastTime } from "./format";
import { InfoTip, keepFocus, useTitle } from "./ui";

/**
 * On every page while the server does not answer: how old the values on it are. It goes away by itself. A restart that
 * this tab started has a dialog of its own, so nothing here tells the user to look for a problem.
 */
export function ConnectionNotice({ onRetry }: { onRetry: () => Promise<void> }) {
  const { t } = useTranslation();
  const { state, at } = useConnection();
  const restarting = useExpectedRestart();
  const [trying, setTrying] = useState(false);
  const values = { time: lastTime(at) };
  return (
    <div role="status">
      {state === "lost" && !restarting && (
        <Alert className="mb-6">
          <Unplug className="text-warning-text" />
          <AlertTitle>{navigator.onLine ? t("connection.lost.title") : t("connection.offline.title")}</AlertTitle>
          <AlertDescription>
            <p>{navigator.onLine ? t("connection.lost.description", values) : t("connection.offline.description", values)}</p>
            <Button
              size="sm"
              variant="outline"
              // Not `disabled`: the button would lose the focus each time.
              aria-disabled={trying || undefined}
              className="aria-disabled:opacity-50"
              onClick={() => {
                if (trying) return;
                setTrying(true);
                void onRetry().finally(() => {
                  setTrying(false);
                  keepFocus();
                });
              }}
            >
              {trying ? <Loader2 className="animate-spin" /> : <RefreshCw />}
              {t("connection.lost.retry")}
            </Button>
          </AlertDescription>
        </Alert>
      )}
    </div>
  );
}

/** Takes the place of live values that are not true any more. `compact` leaves out the time, for the top bar. */
export function Reconnecting({ at, compact }: { at: number; compact?: boolean }) {
  const { t } = useTranslation();
  const label = (
    <span className="text-warning-text flex items-center gap-1.5 text-xs font-medium">
      <Unplug className="size-3.5 shrink-0" aria-hidden />
      {t("connection.reconnecting")}
    </span>
  );
  if (compact) return label;
  return (
    <div className="space-y-0.5 px-2 py-1.5">
      {label}
      <span className="text-muted-foreground block pl-5 text-xs tabular-nums">{t("connection.last_update", { time: lastTime(at) })}</span>
    </div>
  );
}

/** Below live values that the page has to ask for, because the server's own updates do not get through. */
export function SlowRefresh() {
  const { t } = useTranslation();
  return (
    <span className="text-muted-foreground flex items-center gap-1.5 px-2 pb-1.5 pl-5 text-xs tabular-nums">
      {t("connection.polling", { seconds: fixed(PROBE_MS / 1000) })}
      <InfoTip label={t("connection.polling_about")}>{t("connection.polling_tip")}</InfoTip>
    </span>
  );
}

/** The whole screen while a page that has not loaded yet gets no answer. Its queries keep asking, so it opens by itself. */
export function Unreachable({ error }: { error: Error }) {
  const { t } = useTranslation();
  useTitle(t("connection.unreachable.tab"));
  return (
    <main className="grid min-h-screen place-items-center p-4">
      {/* It takes the place of the whole page, so it is announced like an error. */}
      <Alert role="alert" className="max-w-md">
        <Unplug className="text-warning-text" />
        <AlertTitle>{t("connection.lost.title")}</AlertTitle>
        <AlertDescription>
          <p>{t("connection.unreachable.description")}</p>
          {error.message && (
            <p lang={error instanceof HttpError && error.server ? "en" : undefined} className="font-mono text-xs break-words">
              {error.message}
            </p>
          )}
        </AlertDescription>
      </Alert>
    </main>
  );
}
