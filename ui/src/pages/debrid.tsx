import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { CircleAlert, Copy, ExternalLink, Info, Loader2, LogIn, Pencil, PlugZap, Plus, RefreshCw, Trash2, TriangleAlert } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { toast } from "sonner";
import { api, body, HttpError, type Schemas } from "../api/client";
import {
  type AccountView,
  accountStates,
  accountTones,
  canReconnect,
  type Service,
  serves,
  serviceNames,
  services,
  tokenPages,
} from "../debrid";
import { useOutdated } from "../connection";
import { DEBRID_ACCOUNTS, useDebridAccounts } from "../debrid-accounts";
import { ago, bytes, date, num, stamp } from "../format";
import { copyText, draftRevision, type Editing, MASK, notAPassword, rebased, staleEntry, StaleSettings, usePatchSettings, useSettings, uuid } from "../settings";
import { cn } from "@/lib/utils";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { ConfirmButton, EditorSheet, Empty, Fact, Failure, Field, FieldGroup, IconButton, inlineLink, Loading, ReadFailure, SettingsSection, Status, Toggle } from "../ui";

type Account = Schemas["DebridAccount"];
type Plan = Schemas["DebridPlan"];

const blankAccount = (service: Service): Account => ({ id: uuid(), name: "", service, token: "", enabled: true });

/** The debrid accounts; each change saves at once, like Providers. The server asks the service before it takes a token. */
export function DebridAccounts({ title, description }: { title: string; description: string }) {
  const { t } = useTranslation();
  const settings = useSettings();
  const save = usePatchSettings();
  const client = useQueryClient();
  const status = useDebridAccounts(5000, true);
  const old = useOutdated() || status.isError;
  const [editing, setEditing] = useState<Editing<Account> | null>(null);

  // A failed refresh keeps the cached settings, and with them an open editor. Settings shows the error above.
  if (!settings.data)
    return (
      <SettingsSection title={title} description={description}>
        {settings.isError ? <Failure error={settings.error} /> : <Loading />}
      </SettingsSection>
    );

  const view = settings.data;
  const locked = view.locked.some((l) => l === "debrid" || l === "debrid.accounts" || l.startsWith("debrid.accounts."));
  const accounts = view.settings.debrid.accounts;
  const clients = view.settings.torrents.clients;
  const viewOf = (id: string | undefined) => status.data?.find((a) => a.id === id);
  // Accounts that left the settings while files still need them.
  const removed = status.data?.filter((a) => a.state === "removed" && !accounts.some((x) => x.id === a.id)) ?? [];
  const now = accounts.find((a) => a.id === editing?.initial.id);
  if (editing && !editing.saved && !editing.stored && now) setEditing({ ...editing, stored: true });
  const stale = editing && !save.isPending ? staleEntry(editing, now) : null;
  // Only the list, on the revision it was read at: a stale page must not revert any other setting saved elsewhere.
  const store = (next: Account[]) => save.mutate({ revision: view.revision, changes: { debrid: { accounts: next } } });
  const onSave = (account: Account) => {
    if (!editing) return;
    const revision = draftRevision(editing, account.token !== editing.initial.token, view.revision);
    const next = editing.saved ? accounts.map((x) => (x.id === account.id ? account : x)) : [...accounts, account];
    save.mutate({ revision, changes: { debrid: { accounts: next } } }, {
      onSuccess: () => setEditing((current) => (current?.initial === editing.initial ? null : current)),
      onError: (error) => {
        if (!(error instanceof StaleSettings)) return;
        setEditing((current) => (current?.initial === editing.initial ? rebased(current, client) : current));
      },
    });
  };
  const add = (service: Service = "torbox") => {
    save.reset();
    setEditing({ initial: blankAccount(service), saved: false, revision: view.revision });
  };
  const addButton = (variant: "default" | "outline") => (
    <Button variant={variant} disabled={locked} onClick={() => add()}>
      <Plus />
      {t("debrid.add")}
    </Button>
  );

  return (
    <SettingsSection title={title} description={description} actions={addButton("default")}>
      {locked && (
        <Alert>
          <Info />
          <AlertDescription>{t("debrid.locked")}</AlertDescription>
        </Alert>
      )}
      {save.isError && editing === null && <Failure error={save.error} />}
      <ReadFailure query={status} />
      {view.settings.network.provider_proxy.enabled && (
        <Alert>
          <TriangleAlert className="text-warning-text" />
          <AlertDescription>{t("debrid.no_proxy")}</AlertDescription>
        </Alert>
      )}
      {accounts.length === 0 ? (
        <Empty title={t("debrid.empty.title")} action={!locked && addButton("outline")}>
          {t("debrid.empty.description")}
        </Empty>
      ) : (
        <ul className="bg-card divide-y rounded-lg border">
          {accounts.map((a) => {
            const users = clients.filter((c) => c.account === a.id).length;
            const files = viewOf(a.id)?.files;
            const edit = () => {
              if (save.isPending) return;
              save.reset();
              setEditing({ initial: a, saved: true, revision: view.revision });
            };
            return (
              <li key={a.id} className="flex items-start gap-3 px-3 py-2.5">
                <div className="min-w-0 flex-1 space-y-1">
                  <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                    <span className="min-w-0 truncate font-medium">{a.name}</span>
                    {/* An account named after its service says it once. */}
                    {a.name !== serviceNames[a.service] && <Badge variant="secondary">{serviceNames[a.service]}</Badge>}
                    {a.enabled === false && <Badge variant="outline">{t("common.disabled")}</Badge>}
                  </div>
                  <Summary account={viewOf(a.id)} old={old} onToken={locked ? undefined : edit} />
                </div>
                <div className="flex shrink-0 gap-2 max-sm:[&_button]:size-9">
                  <IconButton
                    // Not `disabled`: a sheet cancelled while its save runs gives focus back to this button.
                    aria-disabled={save.isPending}
                    className="aria-disabled:opacity-50"
                    label={locked ? t("debrid.view", { name: a.name }) : t("debrid.edit", { name: a.name })}
                    onClick={edit}
                  >
                    <Pencil />
                  </IconButton>
                  {!locked && (
                    <ConfirmButton
                      icon={<Trash2 />}
                      label={t("debrid.remove.label", { name: a.name })}
                      title={t("debrid.remove.title", { name: a.name })}
                      // Whole sentences, each its own message, shown one after another.
                      message={[
                        files == null
                          ? t("debrid.remove.files_unknown")
                          : files > 0
                            ? t("debrid.remove.files", { count: files })
                            : t("debrid.remove.no_files"),
                        users > 0 && t("debrid.remove.clients", { count: users }),
                        t("debrid.remove.kept", { service: serviceNames[a.service] }),
                      ]
                        .filter(Boolean)
                        .join(" ")}
                      confirm={t("common.remove")}
                      onConfirm={() => store(accounts.filter((x) => x.id !== a.id))}
                    />
                  )}
                </div>
              </li>
            );
          })}
        </ul>
      )}
      {removed.map((a) => (
        <Alert key={a.id}>
          <TriangleAlert className="text-warning-text" />
          <AlertDescription>
            <p>{t("debrid.removed.files", { count: a.files, service: serviceNames[a.service] })}</p>
            {!locked && (
              <Button type="button" variant="outline" size="sm" className="mt-2" onClick={() => add(a.service)}>
                <Plus />
                {t("debrid.removed.add")}
              </Button>
            )}
          </AlertDescription>
        </Alert>
      ))}
      {accounts.length > 0 && clients.length === 0 && (
        <Alert>
          <Info />
          <AlertDescription>
            <p>
              <Trans
                i18nKey="debrid.next.description"
                components={{ settings_link: <Link to="/settings/download-client#torrent-clients" className={inlineLink} /> }}
              />
            </p>
          </AlertDescription>
        </Alert>
      )}
      <AccountSheet
        account={editing?.initial ?? null}
        existing={!!editing?.saved}
        stale={stale}
        locked={locked}
        status={editing?.saved ? viewOf(editing.initial.id) : undefined}
        read={status}
        old={old}
        error={editing ? save.error : null}
        saving={save.isPending}
        onSave={onSave}
        onClose={() => {
          // A settled save belongs to the closed sheet; a pending one still reports on the list.
          if (!save.isPending) save.reset();
          setEditing(null);
        }}
      />
    </SettingsSection>
  );
}

/** "Pro plan · until Mar 3, 2027". The service names the plan, so its name stays as it is. */
function PlanLine({ plan }: { plan: Plan }) {
  const { t } = useTranslation();
  const ended = plan.expires_at != null && plan.expires_at < Date.now();
  return (
    <>
      {t("debrid.plan.name", { name: plan.name })}
      {plan.expires_at != null && (
        <span title={stamp(plan.expires_at)} className={ended ? "text-destructive" : undefined}>
          {" · "}
          {ended ? t("debrid.plan.expired", { date: date(plan.expires_at) }) : t("debrid.plan.until", { date: date(plan.expires_at) })}
        </span>
      )}
    </>
  );
}

/** What the service said about a plan beside its name and end. */
function Limits({ plan }: { plan: Plan }) {
  const { t } = useTranslation();
  const cooldown = plan.cooldown_until != null && plan.cooldown_until > Date.now() ? plan.cooldown_until : null;
  return (
    <>
      {plan.max_torrent_bytes != null && <p className="text-muted-foreground">{t("debrid.plan.largest", { size: bytes(plan.max_torrent_bytes) })}</p>}
      {cooldown != null && (
        <p className="flex items-start gap-2 text-warning-text">
          <TriangleAlert className="mt-0.5 size-4 shrink-0" />
          <span title={stamp(cooldown)}>{t("debrid.plan.cooldown", { time: ago(cooldown) })}</span>
        </p>
      )}
    </>
  );
}

/** How an account is doing: its state and plan, what depends on it, and what to do when it serves nothing. */
/** `old`: it could not be renewed. `onToken` opens the editor, where a person signs in again. */
function Summary({ account: a, old, onToken }: { account?: AccountView; old: boolean; onToken?: () => void }) {
  const { t } = useTranslation();
  if (!a) return null;
  const tone = accountTones[a.state];
  const caption = "text-muted-foreground text-xs text-pretty";
  return (
    <div className="space-y-1 text-xs">
      {/* The badge beside the name says that it is disabled. */}
      {a.state !== "disabled" && (
        <p className="flex flex-wrap items-center gap-x-2 gap-y-0.5">
          <Status tone={old ? "muted" : tone}>{t(accountStates[a.state])}</Status>
          {a.plan && (
            <span className="text-muted-foreground">
              <PlanLine plan={a.plan} />
            </span>
          )}
        </p>
      )}
      <p className="text-muted-foreground tabular-nums">
        {t("debrid.files", { count: a.files })}
        {a.troubled_files > 0 && serves(a.state) && (
          <span className="text-warning-text"> · {t("debrid.files_troubled", { count: a.troubled_files })}</span>
        )}
      </p>
      {a.state === "disabled" && a.files > 0 && <p className={caption}>{t("debrid.advice.disabled")}</p>}
      {/* The server's reason says what to do next too. */}
      {a.reason && a.state !== "disabled" && (
        <p lang="en" className={cn("break-words", tone === "destructive" ? "text-destructive" : "text-muted-foreground")}>
          {a.reason}
        </p>
      )}
      {a.state === "quota" && (
        <p className={caption} title={a.retry_at != null ? stamp(a.retry_at) : undefined}>
          {a.retry_at != null ? t("debrid.advice.quota_until", { time: ago(a.retry_at) }) : t("debrid.advice.quota")}
        </p>
      )}
      {a.unanswered && (
        <p className={caption}>
          <Trans i18nKey="debrid.unanswered" values={{ error: a.unanswered }} components={{ server: <span lang="en" /> }} />
        </p>
      )}
      {canReconnect(a.state) && <Reconnect id={a.id} next={a.retry_at} />}
      {a.state === "unauthorized" && onToken && (
        <div className="pt-1">
          <Button type="button" variant="outline" size="xs" className="max-sm:h-9" onClick={onToken}>
            <LogIn />
            {t("debrid.sign_in.again")}
          </Button>
        </div>
      )}
    </div>
  );
}

/** Asks the service again now, instead of waiting for the next automatic try. */
export function Reconnect({ id, next }: { id: string; next?: number | null }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const reconnect = useMutation({
    mutationFn: () => body(api.POST("/api/v1/debrid/accounts/{id}/reconnect", { params: { path: { id } } })),
    // Also after a refusal, which can come with a new reason.
    onSettled: () => {
      void client.invalidateQueries({ queryKey: DEBRID_ACCOUNTS });
      void client.invalidateQueries({ queryKey: ["file"] });
      void client.invalidateQueries({ queryKey: ["files"] });
    },
  });
  return (
    <div className="flex flex-wrap items-center gap-x-3 gap-y-1 pt-1">
      <Button type="button" variant="outline" size="xs" className="max-sm:h-9" disabled={reconnect.isPending} onClick={() => reconnect.mutate()}>
        {reconnect.isPending ? <Loader2 className="animate-spin" /> : <RefreshCw />}
        {t("debrid.reconnect")}
      </Button>
      {reconnect.isError ? (
        <span role="alert" lang="en" className="text-destructive min-w-0 text-xs break-words">
          {reconnect.error.message}
        </span>
      ) : (
        next != null && (
          <span className="text-muted-foreground text-xs" title={stamp(next)}>
            {t("debrid.next_try", { time: ago(next) })}
          </span>
        )
      )}
    </div>
  );
}

/** Add, edit or (when locked) view one account. */
function AccountSheet({
  account,
  existing,
  stale,
  locked,
  status,
  read,
  old,
  error,
  saving,
  onSave,
  onClose,
}: {
  account: Account | null;
  existing: boolean;
  /** Whether the saved account changed or was removed since the sheet opened. */
  stale: "changed" | "removed" | null;
  locked: boolean;
  status?: AccountView;
  /** The read that `status` is from, and whether it is `old`. */
  read: ReturnType<typeof useDebridAccounts>;
  old: boolean;
  error: Error | null;
  saving: boolean;
  onSave: (account: Account) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [draft, setDraft] = useState<Account | null>(account);
  // What a sign-in gave. It is saved as the token.
  const [given, setGiven] = useState<string | null>(null);
  const signedIn = given !== null && given === draft?.token;
  const [waiting, setWaiting] = useState(false);
  useEffect(() => {
    setDraft(account);
    setGiven(null);
  }, [account]);
  // An open select menu is outside the fieldset, so `frozen` stops it here.
  const set = (patch: Partial<Account>) => !frozen && setDraft((d) => (d ? { ...d, ...patch } : d));
  const isNew = account !== null && !existing;
  // Closing on success would drop an edit made while the save runs.
  const frozen = locked || saving || !!stale;
  const files = status?.files ?? 0;
  // Then a sign-in is all there is to save, and it saves by itself: "Signed in" looks as if it had.
  const signInOnly = existing && JSON.stringify({ ...draft, token: account?.token }) === JSON.stringify(account);

  return (
    <EditorSheet
      open={account !== null}
      title={isNew ? t("debrid.sheet.title_add") : locked ? (account?.name ?? "") : t("debrid.sheet.title_edit", { name: account?.name })}
      description={locked ? t("debrid.sheet.description_locked") : isNew ? t("debrid.sheet.description_add") : t("debrid.sheet.description_edit")}
      dirty={JSON.stringify(draft) !== JSON.stringify(account)}
      saving={saving}
      error={error}
      stale={stale ? (stale === "removed" ? t("debrid.sheet.removed") : t("debrid.sheet.stale")) : undefined}
      submit={isNew ? t("debrid.sheet.submit_add") : t("common.save_changes")}
      blocked={waiting}
      readOnly={locked}
      onSubmit={() => draft && !frozen && onSave({ ...draft, name: draft.name.trim() || serviceNames[draft.service] })}
      onClose={onClose}
    >
      {draft && (
        <>
          <fieldset disabled={frozen} className="min-w-0 space-y-4">
            {existing ? (
              <Field label={t("debrid.sheet.service")} layout="horizontal">
                <p className="sm:pt-1.5">{serviceNames[draft.service]}</p>
              </Field>
            ) : (
              <Field id="debrid-service" label={t("debrid.sheet.service")} layout="horizontal">
                {/* A token of one service never goes to the other. */}
                <Select value={draft.service} onValueChange={(service) => set({ service: service as Service, token: "" })}>
                  <SelectTrigger id="debrid-service" className="w-full">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {services.map((s) => (
                      <SelectItem key={s} value={s}>
                        {serviceNames[s]}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </Field>
            )}
            {!locked && !stale && (
              <Field label={t("debrid.sign_in.label")} layout="horizontal" hint={t("debrid.sign_in.hint", { service: serviceNames[draft.service] })}>
                {/* Keyed, so another service starts over. */}
                <SignIn
                  key={draft.service}
                  service={draft.service}
                  done={signedIn}
                  onWaiting={setWaiting}
                  onToken={(token) => {
                    setGiven(token);
                    set({ token });
                    if (signInOnly) onSave({ ...draft, token });
                  }}
                />
              </Field>
            )}
            <Field
              id="debrid-token"
              label={t("debrid.sheet.token")}
              layout="horizontal"
              hint={existing ? t("debrid.sheet.token_hint_edit") : t("debrid.sheet.token_hint_add")}
            >
              <Input
                id="debrid-token"
                type="password"
                className="font-mono"
                {...notAPassword}
                // The mask of a saved token. i18next-instrument-ignore-next-line
                placeholder={draft.token === MASK ? "••••••••" : undefined}
                required={draft.token !== MASK}
                value={draft.token === MASK ? "" : draft.token}
                onChange={(e) => set({ token: e.target.value.trim() || (existing && account?.token === MASK ? MASK : "") })}
              />
              <a href={tokenPages[draft.service]} target="_blank" rel="noreferrer" className="text-primary relative inline-flex items-center gap-1 text-xs hover:underline after:absolute after:-inset-y-1 after:inset-x-0">
                {t("debrid.sheet.token_page", { service: serviceNames[draft.service] })}
                <ExternalLink className="size-3" aria-hidden />
              </a>
            </Field>
            <Field id="debrid-name" label={t("debrid.sheet.name")} layout="horizontal">
              <Input
                id="debrid-name"
                maxLength={100}
                placeholder={serviceNames[draft.service]}
                value={draft.name}
                onChange={(e) => set({ name: e.target.value })}
              />
            </Field>
            <Toggle
              id="debrid-enabled"
              label={t("common.enabled")}
              hint={existing && files > 0 ? t("debrid.sheet.enabled_files", { count: files }) : t("debrid.sheet.enabled_hint")}
              disabled={frozen}
              checked={draft.enabled ?? true}
              onChange={(enabled) => set({ enabled })}
            />
          </fieldset>
          {/* The save asks the service itself. */}
          {!stale && <TokenTest key={`${draft.service}|${draft.token}`} account={draft} existing={existing} now={signedIn && !signInOnly} />}
          {status && !isNew && (
            <>
              {/* The sheet covers the notice of the page. `EditorSheet` speaks while the whole server is away. */}
              <ReadFailure query={read} />
              <Facts account={status} old={old} />
            </>
          )}
        </>
      )}
    </EditorSheet>
  );
}

/**
 * Signs in at the service with a code that a person confirms there. `onToken` gets what to save as the account's token,
 * and `done` says that the editor still has it. `onWaiting` says whether a code waits: saving then would lose it.
 * Nothing goes on once this is gone.
 */
function SignIn({
  service,
  done,
  onWaiting,
  onToken,
}: {
  service: Service;
  done: boolean;
  onWaiting: (waiting: boolean) => void;
  onToken: (token: string) => void;
}) {
  const { t } = useTranslation();
  const name = serviceNames[service];
  const start = useMutation({ mutationFn: () => body(api.POST("/api/v1/debrid/sign-ins", { body: { service } })), gcTime: 0 });
  const started = start.data;
  // A server that is away for a moment ends nothing.
  const ended = (error: Error | null) => error instanceof HttpError && error.status === 409;
  const answer = useQuery({
    // Not below `debrid`: the events of the torrent list would ask the service more often than it allows.
    queryKey: ["debrid-sign-in", started?.id],
    queryFn: () => body(api.POST("/api/v1/debrid/sign-ins/{id}", { params: { path: { id: started?.id ?? "" } } })),
    enabled: !!started,
    refetchInterval: ({ state }) => (state.data?.token || ended(state.error) ? false : (started?.ask_every ?? 5) * 1000),
    // The page of the service is in front while the person confirms the code.
    refetchIntervalInBackground: true,
    // Most answers are the same, and the time left is new each time.
    notifyOnChangeProps: "all",
    retry: false,
    gcTime: 0,
  });
  const token = answer.data?.token;
  useEffect(() => {
    if (token) onToken(token);
    // Once for each token.
  }, [token]);
  const error = start.error ?? (!token && ended(answer.error) ? answer.error : null);
  // Only the server says when the code has ended. The clock here can be wrong.
  const waiting = started && !token && !error ? started : null;
  const busy = start.isPending || !!waiting;
  useEffect(() => {
    onWaiting(busy);
    return () => onWaiting(false);
  }, [busy]);

  // The button, the code and the result take each other's place. A focus that was on the last one goes to the next.
  const box = useRef<HTMLDivElement>(null);
  const shown = useRef(false);
  useEffect(() => {
    const lost = shown.current && document.activeElement?.contains(box.current);
    shown.current = true;
    if (lost) (box.current?.querySelector("a") ?? box.current?.querySelector("button") ?? box.current)?.focus();
  }, [waiting?.id, done]);

  return (
    <div ref={box} tabIndex={-1} className="space-y-2 outline-none">
      {waiting ? (
        <>
          <p>{t("debrid.sign_in.code", { service: name })}</p>
          <p className="flex items-center gap-1">
            <span className="font-mono text-lg tracking-widest">{waiting.code}</span>
            <IconButton
              size="icon-xs"
              className="max-sm:size-9"
              label={t("debrid.sign_in.copy")}
              onClick={() =>
                void copyText(waiting.code)
                  .then(() => toast.success(t("common.copied")))
                  .catch((e: Error) => toast.error(e.message))
              }
            >
              <Copy />
            </IconButton>
          </p>
          {service === "real_debrid" && <p className="text-muted-foreground text-xs">{t("debrid.sign_in.name")}</p>}
          <div className="flex flex-wrap gap-2">
            <Button asChild>
              <a href={waiting.page} target="_blank" rel="noreferrer">
                <ExternalLink />
                {t("debrid.sign_in.open", { service: name })}
              </a>
            </Button>
            <Button type="button" variant="outline" onClick={() => start.reset()}>
              {t("common.cancel")}
            </Button>
          </div>
        </>
      ) : (
        <Button type="button" variant="outline" disabled={start.isPending} onClick={() => start.mutate()}>
          {start.isPending ? <Loader2 className="animate-spin" /> : <LogIn />}
          {done ? t("debrid.sign_in.again") : t("debrid.sign_in.button", { service: name })}
        </Button>
      )}
      {/* Always mounted, so screen readers announce what appears in it. */}
      <div role="status">
        {waiting && (
          <p className="text-muted-foreground flex items-center gap-2 text-xs" title={stamp(waiting.ends_at)}>
            <Loader2 className="size-3.5 shrink-0 animate-spin" />
            {t("debrid.sign_in.waiting", { time: ago(waiting.ends_at) })}
          </p>
        )}
        {done && !waiting && <Status tone="success">{t("debrid.sign_in.done")}</Status>}
      </div>
      {error && (
        <p role="alert" lang="en" className="text-destructive text-xs break-words">
          {error.message}
        </p>
      )}
    </div>
  );
}

// Remounted (keyed) when the service or the token changes, so a stale result never shows. `now`: starts by itself.
function TokenTest({ account, existing, now }: { account: Account; existing: boolean; now: boolean }) {
  const { t } = useTranslation();
  const test = useMutation({
    mutationFn: () =>
      body(api.POST("/api/v1/debrid/test", { body: { service: account.service, token: account.token ?? "", id: existing ? account.id : null } })),
    gcTime: 0,
  });
  useEffect(() => {
    if (now) test.mutate();
    // Only when it appears.
  }, []);
  const result = test.data;
  const failed = test.error?.message ?? result?.error;
  return (
    <div className="space-y-2">
      <div className="flex flex-wrap items-center gap-3">
        <Button type="button" variant="outline" disabled={test.isPending || !account.token} onClick={() => test.mutate()}>
          {test.isPending ? <Loader2 className="animate-spin" /> : <PlugZap />}
          {t("common.test_connection")}
        </Button>
        {/* Always mounted, so screen readers announce a result that appears in it. */}
        <span role="status">{!test.isPending && result && !failed && <Status tone="success">{t("debrid.sheet.token_works")}</Status>}</span>
        {!test.isPending && failed && (
          <p role="alert" lang="en" className="text-destructive flex min-w-0 items-start gap-2 break-words">
            <CircleAlert className="mt-0.5 size-4 shrink-0" />
            {failed}
          </p>
        )}
      </div>
      {result?.plan && !failed && (
        <>
          <p className="text-muted-foreground">
            <PlanLine plan={result.plan} />
          </p>
          <Limits plan={result.plan} />
        </>
      )}
      {result?.known && <p className="text-muted-foreground">{t("debrid.sheet.known", { count: result.files })}</p>}
    </div>
  );
}

/** What the last look and the traffic of this run say about a saved account. */
function Facts({ account: a, old }: { account: AccountView; old: boolean }) {
  const { t } = useTranslation();
  return (
    <FieldGroup title={t("debrid.facts.title")}>
      {a.plan && <Limits plan={a.plan} />}
      <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1.5">
        <Fact label={t("debrid.facts.checked")} title={a.checked_at != null ? stamp(a.checked_at) : undefined}>
          {a.checked_at != null ? ago(a.checked_at) : "–"}
        </Fact>
        <Fact label={t("debrid.facts.files")}>{num(a.files)}</Fact>
        <Fact label={t("debrid.facts.open")}>{old ? "–" : num(a.usage.open_reads)}</Fact>
        <Fact label={t("debrid.facts.received")}>{bytes(a.usage.fetched_bytes)}</Fact>
        <Fact label={t("debrid.facts.served")}>{bytes(a.usage.served_bytes)}</Fact>
        <Fact label={t("debrid.facts.requests")}>{num(a.usage.api_requests + a.usage.file_requests)}</Fact>
      </dl>
      <p className="text-muted-foreground text-xs">{t("debrid.facts.since")}</p>
    </FieldGroup>
  );
}
