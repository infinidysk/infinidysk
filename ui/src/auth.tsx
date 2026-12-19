import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { type FormEvent, type ReactNode, useEffect, useRef, useState } from "react";
import { CircleAlert, Loader2, RotateCcw } from "lucide-react";
import { Trans, useTranslation } from "react-i18next";
import { useSearchParams } from "react-router";
import { api, body, HttpError, type Schemas } from "./api/client";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Failure, useTitle } from "./ui";
import { duration, num, pct } from "./format";
import { switching, useSwitching } from "./database";
import type { MessageKey } from "./i18n";
import type { TFunction } from "i18next";

export const authKey = ["auth"];

export function useAuth() {
  return useQuery({ queryKey: authKey, queryFn: () => body(api.GET("/api/v1/auth")) });
}

export function Wordmark() {
  return (
    <span translate="no">
      {/* The product name is the same in every language. i18next-instrument-ignore-next-line */}
      infini<span className="text-primary">dysk</span>
    </span>
  );
}

export function Spinner() {
  return (
    <main className="grid min-h-screen place-items-center">
      <Loader2 className="text-muted-foreground size-6 animate-spin" />
    </main>
  );
}

/** Renders `children` once signed in; otherwise the setup or login form, or why the
 * import from C# failed. While the switch to PostgreSQL runs, its progress. */
export function Gate({ children }: { children: ReactNode }) {
  const client = useQueryClient();
  const since = useSwitching();
  const cutover = useQuery({
    queryKey: ["cutover"],
    queryFn: () => body(api.GET("/api/v1/database/cutover", { cache: "no-store" })),
    retry: false,
    refetchInterval: (query) => {
      const data = query.state.data;
      return since != null || !data || data.state === "running" ? 1000 : false;
    },
    refetchIntervalInBackground: true,
  });
  const upgrade = useQuery({
    queryKey: ["upgrade"],
    queryFn: () => body(api.GET("/api/v1/upgrade/status", { cache: "no-store" })),
    refetchInterval: (query) => {
      const state = query.state.data?.state;
      return !state || state === "importing" || state === "failed" ? 1000 : false;
    },
    refetchIntervalInBackground: true,
  });
  const cut = cutover.isError ? undefined : cutover.data;
  // The new process answers: the switch is over, on PostgreSQL or back on SQLite with the reason.
  const switched = since != null && cut?.state === "none" && cut.started_ms !== since;
  useEffect(() => {
    if (!switched) return;
    switching.end();
    void client.invalidateQueries();
  }, [switched, client]);
  if (cut?.state === "running") return <CutoverProgress progress={cut.progress ?? null} />;
  if (since != null && !switched) return <CutoverProgress progress={null} />;
  if (cutover.isPending) return <Spinner />;
  if (upgrade.isPending) return <Spinner />;
  if (upgrade.data?.state === "importing") return <UpgradeProgress status={upgrade.data} reconnecting={upgrade.isError} />;
  if (upgrade.data?.state === "failed") return <UpgradeFailed status={upgrade.data} />;
  if (upgrade.isError && !upgrade.data) return <main className="grid min-h-screen place-items-center p-4"><Failure error={upgrade.error} /></main>;
  return <Signed>{children}</Signed>;
}

type CountedStage = Exclude<Schemas["UpgradeStage"], "finishing">;
const upgradePhases: Record<CountedStage, MessageKey> = {
  copying: "auth.upgrade.phase.copying_source",
  checking: "auth.upgrade.phase.checking_source",
  directories: "auth.upgrade.phase.directories",
  nzbs: "auth.upgrade.phase.nzbs",
  files: "auth.upgrade.phase.files",
};
const upgradeDone: Record<CountedStage, MessageKey> = {
  copying: "auth.upgrade.done.copying",
  checking: "auth.upgrade.done.checking",
  directories: "auth.upgrade.done.directories",
  nzbs: "auth.upgrade.done.nzbs",
  files: "auth.upgrade.done.files",
};
const upgradeTotals: Record<CountedStage, MessageKey> = {
  copying: "auth.upgrade.total.copying",
  checking: "auth.upgrade.total.checking",
  directories: "auth.upgrade.total.directories",
  nzbs: "auth.upgrade.total.nzbs",
  files: "auth.upgrade.total.files",
};
// SQLite installs skip the copy, so it is not a numbered step.
const upgradeSteps: CountedStage[] = ["checking", "directories", "nzbs", "files"];

function UpgradeProgress({ status, reconnecting }: { status: Schemas["UpgradeStatus"]; reconnecting: boolean }) {
  const { t } = useTranslation();
  useTitle(t("auth.upgrade.tab"));
  const progress = status.progress;
  const stage = progress?.stage;
  const finishing = stage === "finishing";
  const counted = stage && stage !== "finishing" ? stage : undefined;
  const total = progress?.total;
  const completed = progress ? progress.done + progress.skipped : 0;
  const percent = finishing || total == null ? undefined : total > 0 ? Math.min(100, completed / total * 100) : 100;
  const step = stage && stage !== "finishing" ? upgradeSteps.indexOf(stage) + 1 : undefined;
  const phase = finishing ? t("auth.upgrade.finishing") : counted ? t(upgradePhases[counted]) : t("auth.upgrade.preparing");
  return (
    <main className="grid min-h-screen place-items-center p-4">
      <div className="w-full max-w-md space-y-6">
        <div className="flex flex-col items-center gap-3 text-center">
          <img src="/mark.svg" alt="" className="size-12" />
          <h1 className="text-xl font-medium">
            <Trans i18nKey="auth.upgrade.title" components={{ wordmark: <Wordmark /> }} />
          </h1>
        </div>
        <div className="space-y-5 border-y py-5">
          <div className="space-y-2">
            <div className="flex items-center justify-between gap-4 text-sm">
              <p role="status">
                {reconnecting ? t("auth.upgrade.reconnecting") : phase}
                {!reconnecting && step ? (
                  <span className="text-muted-foreground"> · {t("auth.upgrade.step", { step, total: upgradeSteps.length })}</span>
                ) : null}
              </p>
              <span className="text-muted-foreground shrink-0 tabular-nums">{percent === undefined ? "" : pct(percent, 1)}</span>
            </div>
            <div
              className="bg-muted h-1.5 w-full overflow-hidden rounded-full"
              role="progressbar"
              aria-label={phase}
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={percent}
            >
              <div
                className={`bg-primary h-full ${percent === undefined ? "motion-safe:animate-pulse" : ""}`}
                style={{ width: percent === undefined ? "33%" : `${percent}%` }}
              />
            </div>
          </div>
          {progress && counted ? (
            <dl className="space-y-3 text-sm">
              <div className="flex flex-wrap justify-between gap-x-4 gap-y-1">
                <dt className="text-muted-foreground">{t(upgradeDone[counted])}</dt>
                <dd className="font-mono tabular-nums">{num(progress.done)}</dd>
              </div>
              <div className="flex flex-wrap justify-between gap-x-4 gap-y-1">
                <dt className="text-muted-foreground">{t(upgradeTotals[counted])}</dt>
                <dd className="font-mono tabular-nums">{total == null ? t("auth.upgrade.counting") : num(total)}</dd>
              </div>
              {stage === "files" ? (
                <div className="flex flex-wrap justify-between gap-x-4 gap-y-1">
                  <dt className="text-muted-foreground">{t("auth.upgrade.skipped")}</dt>
                  <dd className="font-mono tabular-nums">{num(progress.skipped)}</dd>
                </div>
              ) : null}
              <div className="flex flex-wrap justify-between gap-x-4 gap-y-1">
                <dt className="text-muted-foreground">{t("auth.upgrade.time_left")}</dt>
                <dd className="tabular-nums">
                  {total != null && completed >= total
                    ? t("auth.upgrade.step_finishing")
                    : progress.eta_seconds == null
                      ? t("auth.upgrade.estimating")
                      : duration(progress.eta_seconds)}
                </dd>
              </div>
            </dl>
          ) : null}
        </div>
      </div>
    </main>
  );
}

const cutoverStages: Record<Schemas["ProgressStage"], MessageKey> = {
  copying: "auth.cutover.stage.applying",
  syncing: "auth.cutover.stage.applying",
  verifying: "auth.cutover.stage.verifying",
  switching: "auth.cutover.stage.switching",
};

/** The switch to PostgreSQL; without `progress`, the old process is stopping or the new one is starting. */
function CutoverProgress({ progress }: { progress: Schemas["CutoverProgress"] | null }) {
  const { t } = useTranslation();
  useTitle(t("auth.cutover.title"));
  const phase = progress ? t(cutoverStages[progress.stage]) : t("auth.cutover.restarting");
  const percent = progress && progress.total > 0 ? Math.min(100, (progress.done / progress.total) * 100) : undefined;
  return (
    <main className="grid min-h-screen place-items-center p-4">
      <div className="w-full max-w-md space-y-6">
        <div className="flex flex-col items-center gap-3 text-center">
          <img src="/mark.svg" alt="" className="size-12" />
          <div>
            <h1 className="text-xl font-medium">{t("auth.cutover.title")}</h1>
            <p className="text-muted-foreground mt-1">{t("auth.cutover.description")}</p>
          </div>
        </div>
        <div className="space-y-5 border-y py-5">
          <div className="space-y-2">
            <div className="flex items-center justify-between gap-4 text-sm">
              <p role="status">
                {phase}
                {progress?.table ? <span className="text-muted-foreground font-mono"> · {progress.table}</span> : null}
              </p>
              <span className="text-muted-foreground shrink-0 tabular-nums">{percent === undefined ? "" : pct(percent, 1)}</span>
            </div>
            <div
              className="bg-muted h-1.5 w-full overflow-hidden rounded-full"
              role="progressbar"
              aria-label={phase}
              aria-valuemin={0}
              aria-valuemax={100}
              aria-valuenow={percent}
            >
              <div
                className={`bg-primary h-full ${percent === undefined ? "motion-safe:animate-pulse" : ""}`}
                style={{ width: percent === undefined ? "33%" : `${percent}%` }}
              />
            </div>
          </div>
        </div>
      </div>
    </main>
  );
}

function Signed({ children }: { children: ReactNode }) {
  const auth = useAuth();
  if (auth.isPending) return <Spinner />;
  if (auth.isError) {
    return (
      <main className="grid min-h-screen place-items-center p-4">
        <Alert variant="destructive">
          <CircleAlert />
          <AlertDescription>
            {/* The server's own message, in English, so it is marked as English on a translated page. */}
            <Trans i18nKey="auth.unreachable" values={{ error: auth.error.message }} components={{ server: <span lang="en" /> }} />
          </AlertDescription>
        </Alert>
      </main>
    );
  }
  if (!auth.data.required) return children;
  if (auth.data.setup_required) return <Credentials setup />;
  if (!auth.data.user) return <Credentials setup={false} status={auth.data} />;
  return children;
}

/** The import from C# failed: nothing but this page is served until a retry succeeds. */
function UpgradeFailed({ status }: { status: Schemas["UpgradeStatus"] }) {
  const client = useQueryClient();
  const retry = useMutation({
    mutationFn: async () => {
      const { response } = await api.POST("/api/v1/upgrade/retry");
      if (!response.ok) throw new Error(response.statusText);
    },
    onSettled: () => client.invalidateQueries(),
  });
  const { t } = useTranslation();
  useTitle(t("auth.failed.tab"));
  return (
    <main className="grid min-h-screen place-items-center p-4">
      <div className="w-full max-w-2xl space-y-6">
        <div className="flex flex-col items-center gap-3 text-center">
          <img src="/mark.svg" alt="" className="size-12" />
          <div>
            <h1 className="text-xl font-medium tracking-tight">{t("auth.failed.import_title")}</h1>
            <p className="text-muted-foreground mt-1">{t("auth.failed.import_description")}</p>
          </div>
        </div>
        <Alert variant="destructive">
          <CircleAlert />
          <AlertTitle>{t("auth.failed.cause")}</AlertTitle>
          <AlertDescription>
            <pre lang="en" className="font-mono text-xs break-words whitespace-pre-wrap">{status.error}</pre>
          </AlertDescription>
        </Alert>
        <div className="flex flex-col items-center gap-2">
          <Button onClick={() => retry.mutate()} disabled={retry.isPending}>
            {retry.isPending ? <Loader2 className="animate-spin" /> : <RotateCcw />}
            {retry.isPending ? t("auth.failed.retrying") : t("auth.failed.retry")}
          </Button>
          {retry.isError && <Failure error={retry.error} />}
          <p className="text-muted-foreground text-center text-xs">{t("auth.failed.hint")}</p>
        </div>
      </div>
    </main>
  );
}

/** A 429 whose `Retry-After` says when sign-in opens again. */
class Throttled extends HttpError {
  /** When the server refused (`at`) and when it takes sign-ins again (`until`), in Unix ms. */
  readonly at = Date.now();
  readonly until: number;
  constructor(message: string, seconds: number) {
    super(429, message);
    this.until = this.at + seconds * 1000;
  }
}

/** Seconds from a `Retry-After` header (seconds or an HTTP date); `null` when absent or bad. */
function retryAfter(value: string | null): number | null {
  if (value === null || value.trim() === "") return null;
  const seconds = Number(value);
  if (Number.isFinite(seconds)) return Math.max(0, seconds);
  const date = Date.parse(value);
  return Number.isNaN(date) ? null : Math.max(0, (date - Date.now()) / 1000);
}

/** The sign-in or setup answer; a 429 with `Retry-After` becomes `Throttled`. */
async function credentials(
  request: Promise<{ data?: unknown; error?: unknown; response: Response }>,
): Promise<unknown> {
  const result = await request;
  try {
    return await body(Promise.resolve(result));
  } catch (error) {
    const wait = retryAfter(result.response.headers.get("Retry-After"));
    // A one-second wait is a busy or full sign-in table (or the last second of a lockout):
    // the server's own message says which, so only a longer lockout gets the countdown.
    if (error instanceof HttpError && error.status === 429 && wait !== null && wait > 1) {
      throw new Throttled(error.message, wait);
    }
    throw error;
  }
}

/** "Try again in 25 s", counting down. Screen readers get the first value once, not every tick. */
function ThrottledMessage({ error, onEnd }: { error: Throttled; onEnd: () => void }) {
  const { t } = useTranslation();
  const [now, setNow] = useState(error.at);
  useEffect(() => {
    const tick = () => {
      const time = Date.now();
      setNow(time);
      if (time >= error.until) onEnd();
    };
    const timer = setInterval(tick, 250);
    return () => clearInterval(timer);
  }, [error, onEnd]);
  const left = (from: number) => duration(Math.max(1, Math.ceil((error.until - from) / 1000)));
  return (
    <>
      <span aria-hidden="true">{t("auth.throttled.message", { time: left(Math.max(now, error.at)) })}</span>
      <span className="sr-only">{t("auth.throttled.message", { time: left(error.at) })}</span>
    </>
  );
}

function credentialsError(t: TFunction, error: Error, setup: boolean): ReactNode {
  if (!(error instanceof HttpError)) return t("auth.error.unreachable");
  if (error.status === 401 && !setup) return t("auth.error.wrong");
  if (error.status === 409) return t("auth.error.exists");
  // The server's own message, in English, so it is marked as English on a translated page.
  const message = error.message.charAt(0).toUpperCase() + error.message.slice(1);
  const server = <span lang="en" />;
  return error.status === 400 || error.status === 403 || error.status === 429 ? (
    <Trans i18nKey="auth.error.server" values={{ message }} components={{ server }} />
  ) : (
    <Trans i18nKey="auth.error.server_log" values={{ message }} components={{ server }} />
  );
}

function Credentials({ setup, status }: { setup: boolean; status?: Schemas["AuthStatus"] }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const passwordRef = useRef<HTMLInputElement>(null);
  const [params, setParams] = useSearchParams();
  // Read once, then dropped from the address bar so a reload does not repeat it.
  const [outcome] = useState(() => params.get("sso"));
  useEffect(() => {
    if (params.has("sso")) {
      setParams(
        (p) => {
          p.delete("sso");
          return p;
        },
        { replace: true },
      );
    }
  }, [params, setParams]);
  const passwordLogin = setup || !!status?.password_login;
  const sso = !setup && !!status?.sso;
  const ssoName = status?.sso_name || "SSO";
  const [username, setUsername] = useState(setup ? "admin" : "");
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const mismatch = setup && confirm !== "" && confirm !== password;
  const submit = useMutation({
    mutationFn: () => {
      const login = { body: { username, password } };
      return credentials(setup ? api.POST("/api/v1/auth/setup", login) : api.POST("/api/v1/auth/login", login));
    },
    onSuccess: () => client.invalidateQueries(),
    // The disabled submit button drops focus; hand it back to the field most likely to need fixing.
    onError: () => {
      passwordRef.current?.focus();
      passwordRef.current?.select();
    },
  });
  const wrong = !setup && submit.error instanceof HttpError && submit.error.status === 401;
  // Sign in stays off until the server takes sign-ins again; the message then clears.
  const throttled = submit.error instanceof Throttled ? submit.error : null;
  const { reset } = submit;
  useTitle(setup ? t("auth.tab.setup") : t("auth.tab.sign_in"));
  const onSubmit = (event: FormEvent) => {
    event.preventDefault();
    if (setup && confirm !== password) return;
    submit.mutate();
  };

  return (
    <main className="grid min-h-screen place-items-center p-4">
      <form onSubmit={onSubmit} className="w-full max-w-sm space-y-6">
        <div className="flex flex-col items-center gap-3 text-center">
          <img src="/mark.svg" alt="" className="size-12" />
          <div>
            <h1 className="text-xl font-medium tracking-tight">
              {setup ? (
                <Trans i18nKey="auth.title.setup" components={{ wordmark: <Wordmark /> }} />
              ) : (
                <Trans i18nKey="auth.title.sign_in" components={{ wordmark: <Wordmark /> }} />
              )}
            </h1>
            <p className="text-muted-foreground mt-1">
              {setup
                ? t("auth.description.setup")
                : sso && passwordLogin
                  ? t("auth.description.sso_or_password", { name: ssoName })
                  : sso
                    ? t("auth.description.sso")
                    : t("auth.description.password")}
            </p>
          </div>
        </div>
        <div className="bg-card space-y-4 rounded-lg border p-5">
          {outcome === "failed" && (
            <Alert variant="destructive">
              <CircleAlert />
              <AlertDescription>
                {passwordLogin
                  ? t("auth.sso.failed_or_password", { name: ssoName })
                  : t("auth.sso.failed", { name: ssoName })}
              </AlertDescription>
            </Alert>
          )}
          {outcome === "off" && (
            <Alert>
              <CircleAlert />
              <AlertDescription>{t("auth.sso.off")}</AlertDescription>
            </Alert>
          )}
          {passwordLogin && (
            <>
              <div className="space-y-2">
                <Label htmlFor="username">{t("auth.username")}</Label>
                <Input
                  id="username"
                  autoComplete="username"
                  autoCapitalize="none"
                  autoCorrect="off"
                  spellCheck={false}
                  required
                  autoFocus
                  aria-invalid={wrong || undefined}
                  aria-describedby={wrong ? "credentials-error" : undefined}
                  value={username}
                  onChange={(e) => setUsername(e.target.value)}
                />
              </div>
              <div className="space-y-2">
                <Label htmlFor="password">{t("auth.password")}</Label>
                <Input
                  ref={passwordRef}
                  id="password"
                  type="password"
                  autoComplete={setup ? "new-password" : "current-password"}
                  minLength={setup ? 8 : undefined}
                  required
                  aria-invalid={wrong || undefined}
                  aria-describedby={wrong ? "credentials-error" : undefined}
                  value={password}
                  onChange={(e) => setPassword(e.target.value)}
                />
                {setup && <p className="text-muted-foreground text-xs">{t("auth.password_hint")}</p>}
              </div>
              {setup && (
                <div className="space-y-2">
                  <Label htmlFor="confirm-password">{t("auth.confirm_password")}</Label>
                  <Input
                    id="confirm-password"
                    type="password"
                    autoComplete="new-password"
                    required
                    aria-invalid={mismatch}
                    aria-describedby={mismatch ? "confirm-password-error" : undefined}
                    value={confirm}
                    onChange={(e) => setConfirm(e.target.value)}
                  />
                  {mismatch && (
                    <p id="confirm-password-error" className="text-destructive text-xs">
                      {t("auth.mismatch")}
                    </p>
                  )}
                </div>
              )}
              <Button className="w-full" disabled={submit.isPending || mismatch || throttled !== null}>
                {submit.isPending && <Loader2 className="animate-spin" />}
                {submit.isPending
                  ? setup
                    ? t("auth.submit.setup_pending")
                    : t("auth.submit.sign_in_pending")
                  : setup
                    ? t("auth.submit.setup")
                    : t("auth.submit.sign_in")}
              </Button>
              {submit.isError && (
                <div id="credentials-error">
                  <Alert variant="destructive">
                    <CircleAlert />
                    <AlertDescription>
                      {throttled ? (
                        <ThrottledMessage error={throttled} onEnd={reset} />
                      ) : (
                        credentialsError(t, submit.error, setup)
                      )}
                    </AlertDescription>
                  </Alert>
                </div>
              )}
            </>
          )}
          {sso && (
            <>
              {passwordLogin && (
                <div className="text-muted-foreground flex items-center gap-3 text-xs">
                  <span className="bg-border h-px flex-1" />
                  {t("auth.or")}
                  <span className="bg-border h-px flex-1" />
                </div>
              )}
              <Button asChild className="w-full" variant={passwordLogin ? "outline" : "default"}>
                <a href="/auth/oidc/login" title={t("auth.sso.sign_in", { name: ssoName })}>
                  <span className="min-w-0 truncate">{t("auth.sso.sign_in", { name: ssoName })}</span>
                </a>
              </Button>
            </>
          )}
        </div>
      </form>
    </main>
  );
}
