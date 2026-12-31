import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import { Copy, Info, KeyRound, Pencil, Plus, Trash2, TriangleAlert } from "lucide-react";
import { type ReactNode, useEffect, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { toast } from "sonner";
import { api, body, type Schemas } from "../api/client";
import {
  accountStates,
  accountTones,
  clientSaves,
  type Policy,
  policyBlurbs,
  policyId,
  policyTitles,
  refusesAll,
  serves,
  serviceNames,
  suggestedPolicy,
  type TorrentClient,
  usernameFor,
} from "../debrid";
import { useOutdated } from "../connection";
import { useDebridAccounts } from "../debrid-accounts";
import { ago, stamp } from "../format";
import {
  copyPending,
  copyText,
  draftRevision,
  type Editing,
  MASK,
  notAPassword,
  rebased,
  staleEntry,
  StaleSettings,
  TO_TITLE,
  usePatchSettings,
  useSettings,
  uuid,
} from "../settings";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import {
  ConfirmButton,
  EditorSheet,
  Failure,
  Field,
  FieldGroup,
  HowItWorks,
  IconButton,
  inlineLink,
  OptionCards,
  ReadFailure,
  SettingGroup,
  SettingsPanel,
  Status,
} from "../ui";

type Account = Schemas["DebridAccount"];

/** Where the qBittorrent-compatible API is, below the address of this server. */
const QBIT_PATH = "/qbittorrent";

const policyOf = (client: TorrentClient): Policy | null => (client.downloads == null ? null : client.downloads ? "downloads" : "strict");

/** The password of a saved login. It never comes with the settings, only when someone asks for it. */
async function passwordOf(id: string | undefined): Promise<string> {
  const { value } = await body(api.GET("/api/v1/settings/keys/{name}", { params: { path: { name: `torrents.clients.${id}.password` } } }));
  return value;
}

/** How apps send torrents here: the address, and one login for each app. Each change saves at once, like Arr instances. */
export function TorrentClients({ first, address, connection }: { /** Nothing is above it on the page. */ first: boolean; address: URL; connection: (urlBase: string) => ReactNode }) {
  const { t } = useTranslation();
  const settings = useSettings();
  const save = usePatchSettings();
  const query = useQueryClient();
  const accountsRead = useDebridAccounts();
  const accountViews = accountsRead.data;
  const old = useOutdated() || accountsRead.isError;
  const revision = settings.data?.revision;
  // By revision: a changed login has another status at once.
  const used = useQuery({
    queryKey: ["torrents", "clients", revision],
    queryFn: () => body(api.GET("/api/v1/torrents/clients")),
    enabled: !!settings.data?.settings.torrents.clients.length,
    refetchInterval: 15_000,
    placeholderData: keepPreviousData,
  });
  const [editing, setEditing] = useState<Editing<TorrentClient> | null>(null);
  if (!settings.data) return null;

  const view = settings.data;
  const locked = view.locked.some((l) => l === "torrents" || l === "torrents.clients" || l.startsWith("torrents.clients."));
  const clients = view.settings.torrents.clients;
  const accounts = view.settings.debrid.accounts;
  const now = clients.find((c) => c.id === editing?.initial.id);
  if (editing && !editing.saved && !editing.stored && now) setEditing({ ...editing, stored: true });
  const stale = editing && !save.isPending ? staleEntry(editing, now) : null;
  const store = (next: TorrentClient[]) => save.mutate({ revision: view.revision, changes: { torrents: { clients: next } } });

  const onSave = async (client: TorrentClient) => {
    if (!editing) return;
    const open = editing;
    let revision = draftRevision(open, client.password !== open.initial.password, view.revision);
    let list = clients;
    let saved = open.saved;
    try {
      for (const step of clientSaves(open.saved ? open.initial : undefined, client)) {
        const next = saved ? list.map((c) => (c.id === step.id ? step : c)) : [...list, step];
        const answer = await save.mutateAsync({ revision, changes: { torrents: { clients: next } } });
        // The next step goes on top of this one, and the sheet too, in case that step fails.
        ({ revision } = answer);
        list = answer.settings.torrents.clients;
        saved = true;
        const stored = list.find((c) => c.id === client.id);
        if (stored) setEditing((current) => (current && current.initial.id === stored.id ? { initial: stored, saved: true, revision: answer.revision } : current));
      }
      setEditing((current) => (current?.initial.id === open.initial.id ? null : current));
    } catch (error) {
      if (error instanceof StaleSettings) setEditing((current) => (current && current.initial.id === open.initial.id ? rebased(current, query) : current));
    }
  };
  const add = () => {
    save.reset();
    setEditing({
      initial: {
        id: uuid(),
        name: "",
        username: "",
        password: "",
        // With one account there is nothing to pick.
        account: accounts.length === 1 ? accounts[0]!.id : null,
        downloads: null,
      },
      saved: false,
      revision: view.revision,
    });
  };

  const unused = accounts.length === 0 && clients.length === 0;
  return (
    <SettingGroup id="torrent-clients" className="max-w-3xl space-y-6">
      <header className={first ? undefined : "border-t pt-6"}>
        <h2 id="torrent-clients-label" className="font-medium">
          {t("torrent_clients.title")}
        </h2>
        {unused ? (
          // Nothing asks a Usenet install for a debrid account. One line says that there is a way.
          <p className="text-muted-foreground mt-0.5 text-xs text-pretty">
            <Trans i18nKey="torrent_clients.without_account" components={{ settings_link: <Link to="/settings/debrid" state={TO_TITLE} className={inlineLink} /> }} />
          </p>
        ) : (
          <>
            <p className="text-muted-foreground mt-0.5 text-xs text-pretty">{t("torrent_clients.description")}</p>
            <HowItWorks label={t("torrent_clients.how.label")}>
              <li>{t("torrent_clients.how.one_each")}</li>
              <li>{t("torrent_clients.how.refusal")}</li>
              <li>{t("torrent_clients.how.finished")}</li>
              <li>{t("torrent_clients.how.no_seeding")}</li>
            </HowItWorks>
          </>
        )}
      </header>
      {!unused && (
        <>
          <SettingsPanel title={t("torrent_clients.connection")}>{connection(`${address.pathname.replace(/\/+$/, "")}${QBIT_PATH}`)}</SettingsPanel>
          <section aria-labelledby="torrent-logins" className="space-y-2">
            <div className="flex flex-wrap items-end justify-between gap-2">
              <h3 id="torrent-logins" className="text-muted-foreground text-xs font-medium tracking-wide uppercase">
                {t("torrent_clients.logins")}
              </h3>
              {!locked && (
                <Button type="button" variant="outline" size="sm" onClick={add}>
                  <Plus />
                  {t("torrent_clients.add")}
                </Button>
              )}
            </div>
            {locked && (
              <Alert>
                <Info />
                <AlertDescription>{t("torrent_clients.locked")}</AlertDescription>
              </Alert>
            )}
            {save.isError && editing === null && <Failure error={save.error} />}
            <ReadFailure query={[used, accountsRead]} />
            {clients.length === 0 ? (
              <p className="text-muted-foreground bg-card rounded-lg border p-4">{t("torrent_clients.none")}</p>
            ) : (
              <ul className="bg-card divide-y rounded-lg border">
                {clients.map((c) => (
                  <li key={c.id} className="flex items-start gap-3 px-3 py-2.5">
                    <div className="min-w-0 flex-1 space-y-1.5">
                      <span className="block truncate font-medium">{c.name}</span>
                      <PolicyLine client={c} account={accounts.find((a) => a.id === c.account)} />
                      <AccountTrouble account={accountViews?.find((a) => a.id === c.account)} old={old} />
                      <Use status={used.data?.find((s) => s.id === c.id)} />
                      <Login client={c} />
                    </div>
                    <div className="flex shrink-0 gap-2 max-sm:[&_button]:size-9">
                      <IconButton
                        // Not `disabled`: a sheet cancelled while its save runs gives focus back to this button.
                        aria-disabled={save.isPending}
                        className="aria-disabled:opacity-50"
                        label={locked ? t("torrent_clients.view", { name: c.name }) : t("torrent_clients.edit", { name: c.name })}
                        onClick={() => {
                          if (save.isPending) return;
                          save.reset();
                          setEditing({ initial: c, saved: true, revision: view.revision });
                        }}
                      >
                        <Pencil />
                      </IconButton>
                      {!locked && (
                        <ConfirmButton
                          icon={<Trash2 />}
                          label={t("torrent_clients.remove.label", { name: c.name })}
                          title={t("torrent_clients.remove.title", { name: c.name })}
                          message={t("torrent_clients.remove.message")}
                          confirm={t("common.remove")}
                          onConfirm={() => store(clients.filter((x) => x.id !== c.id))}
                        />
                      )}
                    </div>
                  </li>
                ))}
              </ul>
            )}
          </section>
        </>
      )}
      <ClientSheet
        client={editing?.initial ?? null}
        existing={!!editing?.saved}
        stale={stale}
        locked={locked}
        accounts={accounts}
        taken={clients.filter((c) => c.id !== editing?.initial.id).map((c) => c.username)}
        usenet={view.settings.providers.length > 0}
        error={editing ? save.error : null}
        saving={save.isPending}
        onSave={(client) => void onSave(client)}
        onClose={() => {
          // A settled save belongs to the closed sheet; a pending one still reports on the list.
          if (!save.isPending) save.reset();
          setEditing(null);
        }}
      />
    </SettingGroup>
  );
}

/** Where an app's torrents go and what may happen there, or why all of them are refused. */
function PolicyLine({ client, account }: { client: TorrentClient; account?: Account }) {
  const { t } = useTranslation();
  const refused = refusesAll(client);
  const policy = policyOf(client);
  if (refused || !policy || !account)
    return (
      <p className="flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
        <Status tone="warning" wrap>
          {refused === "no_choice" ? t("torrent_clients.refuses.no_choice") : t("torrent_clients.refuses.no_account")}
        </Status>
        {account && <span className="text-muted-foreground min-w-0 break-words">{account.name}</span>}
      </p>
    );
  return (
    <p className="flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
      <Badge variant="secondary">{t(policyTitles[policyId(account.service, policy)])}</Badge>
      <span className="text-muted-foreground min-w-0 break-words">{account.name}</span>
    </p>
  );
}

/** An account that serves nothing holds up its app, and is put right on the Debrid page. */
function AccountTrouble({ account, old }: { account?: Schemas["DebridAccountView"]; old: boolean }) {
  const { t } = useTranslation();
  if (!account || serves(account.state)) return null;
  const tone = accountTones[account.state];
  return (
    <p className="flex flex-wrap items-center gap-x-2 gap-y-0.5 text-xs">
      <Status tone={old ? "muted" : tone === "muted" ? "warning" : tone}>{t(accountStates[account.state])}</Status>
      <Link to="/settings/debrid" state={TO_TITLE} className={inlineLink}>
        {t("torrent_clients.account_link")}
      </Link>
    </p>
  );
}

/** Which Arr signs in with a login, when it last called, and what a person should change. */
function Use({ status }: { status?: Schemas["TorrentClientStatus"] }) {
  const { t } = useTranslation();
  if (!status) return null;
  const { arrs, last_call_at: called, refused_last_day: refused } = status;
  return (
    <div className="text-muted-foreground space-y-1 text-xs">
      <p className="flex flex-wrap gap-x-3 gap-y-0.5">
        {arrs.length > 0 ? <span>{t("torrent_clients.used_by", { arrs: arrs.map((a) => a.name).join(", ") })}</span> : called == null && <span>{t("torrent_clients.unused")}</span>}
        {called != null && <span title={stamp(called)}>{t("torrent_clients.last_call", { time: ago(called) })}</span>}
        {refused > 0 && (
          <Link to="/queue/torrents?status=refused" className={inlineLink}>
            {t("torrent_clients.refused", { count: refused })}
          </Link>
        )}
      </p>
      {status.warnings.map((warning) => (
        <p key={warning} lang="en" className="flex items-start gap-2 text-warning-text">
          <TriangleAlert className="mt-px size-3.5 shrink-0" />
          {warning}
        </p>
      ))}
    </div>
  );
}

/** What to type into the app. The password is read when it is copied. */
function Login({ client }: { client: TorrentClient }) {
  const { t } = useTranslation();
  const done = (copied: Promise<void>) =>
    void copied.then(() => toast.success(t("common.copied"))).catch((e: Error) => toast.error(e.message));
  return (
    <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs">
      <span className="flex min-w-0 items-center gap-1">
        <span className="text-muted-foreground">{t("torrent_clients.username")}</span>
        <span className="min-w-0 truncate font-mono" title={client.username}>
          {client.username}
        </span>
        <IconButton size="icon-xs" className="max-sm:size-9" label={t("torrent_clients.copy_username", { name: client.name })} onClick={() => done(copyText(client.username))}>
          <Copy />
        </IconButton>
      </span>
      <span className="flex items-center gap-1">
        <span className="text-muted-foreground">{t("torrent_clients.password")}</span>
        <span aria-hidden className="font-mono">
          {/* A hidden password. i18next-instrument-ignore-next-line */}
          ••••••••
        </span>
        {/* The clipboard write starts inside the click (copyPending), so Safari accepts it. */}
        <IconButton size="icon-xs" className="max-sm:size-9" label={t("torrent_clients.copy_password", { name: client.name })} onClick={() => done(copyPending(passwordOf(client.id)))}>
          <Copy />
        </IconButton>
      </span>
    </div>
  );
}

/** Add, edit or (when locked) view the login of one app. */
function ClientSheet({
  client,
  existing,
  stale,
  locked,
  accounts,
  taken,
  usenet,
  error,
  saving,
  onSave,
  onClose,
}: {
  client: TorrentClient | null;
  existing: boolean;
  /** Whether the saved login changed or was removed since the sheet opened. */
  stale: "changed" | "removed" | null;
  locked: boolean;
  accounts: Account[];
  /** The usernames of the other logins. */
  taken: string[];
  /** Whether this install has Usenet providers too, which changes what to suggest. */
  usenet: boolean;
  error: Error | null;
  saving: boolean;
  onSave: (client: TorrentClient) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [draft, setDraft] = useState<TorrentClient | null>(client);
  const id = client?.id;
  // By id: a save in two steps moves the entry the draft is compared with, and the choice still to be saved stays.
  useEffect(() => setDraft(client), [id]);
  // An open select menu is outside the fieldset, so `frozen` stops it here.
  const set = (patch: Partial<TorrentClient>) => !frozen && setDraft((d) => (d ? { ...d, ...patch } : d));
  const isNew = client !== null && !existing;
  // Closing on success would drop an edit made while the save runs.
  const frozen = locked || saving || !!stale;
  const account = accounts.find((a) => a.id === draft?.account);
  const moved = !!client?.account && draft?.account !== client.account;
  const policy = draft ? policyOf(draft) : null;
  const username = draft ? draft.username || usernameFor(draft.name, taken) : "";
  const title = (service: Account["service"], value: Policy) => (
    <>
      {t(policyTitles[policyId(service, value)])}
      {suggestedPolicy(service, usenet) === value && <Badge variant="secondary">{t("torrent_clients.sheet.suggested")}</Badge>}
    </>
  );

  return (
    <EditorSheet
      open={client !== null}
      title={isNew ? t("torrent_clients.sheet.title_add") : locked ? (client?.name ?? "") : t("torrent_clients.sheet.title_edit", { name: client?.name })}
      description={locked ? t("torrent_clients.sheet.description_locked") : t("torrent_clients.sheet.description")}
      dirty={JSON.stringify(draft) !== JSON.stringify(client)}
      saving={saving}
      error={error}
      stale={stale ? (stale === "removed" ? t("torrent_clients.sheet.removed") : t("torrent_clients.sheet.stale")) : undefined}
      submit={isNew ? t("torrent_clients.sheet.submit_add") : t("common.save_changes")}
      readOnly={locked}
      onSubmit={() => draft && !frozen && onSave({ ...draft, username })}
      onClose={onClose}
    >
      {draft && (
        <fieldset disabled={frozen} className="min-w-0 space-y-6">
          <FieldGroup title={t("torrent_clients.sheet.login")}>
            <Field id="torrent-client-name" label={t("torrent_clients.sheet.name")} layout="horizontal">
              <Input
                id="torrent-client-name"
                required
                maxLength={100}
                // The name of an app. i18next-instrument-ignore-next-line
                placeholder="Sonarr"
                value={draft.name}
                onChange={(e) => set({ name: e.target.value })}
              />
            </Field>
            <Field id="torrent-client-username" label={t("torrent_clients.username")} layout="horizontal">
              <Input
                id="torrent-client-username"
                className="font-mono"
                maxLength={100}
                autoCapitalize="none"
                autoCorrect="off"
                spellCheck={false}
                {...notAPassword}
                placeholder={username}
                value={draft.username}
                onChange={(e) => set({ username: e.target.value })}
              />
            </Field>
            <Password existing={existing} saved={client?.password ?? ""} value={draft.password ?? ""} onChange={(password) => set({ password })} />
          </FieldGroup>
          <FieldGroup title={t("torrent_clients.sheet.torrents")}>
            <Field
              id="torrent-client-account"
              label={t("torrent_clients.sheet.account")}
              layout="horizontal"
              hint={accounts.length === 0 ? t("torrent_clients.sheet.account_none") : t("torrent_clients.sheet.account_hint")}
            >
              <Select
                value={draft.account ?? ""}
                disabled={accounts.length === 0}
                // Another account, another choice: what one service may do says nothing about the other.
                onValueChange={(next) => set({ account: next, downloads: next === client?.account ? client.downloads : null })}
              >
                <SelectTrigger id="torrent-client-account" className="w-full">
                  <SelectValue placeholder={t("torrent_clients.sheet.account_placeholder")} />
                </SelectTrigger>
                <SelectContent>
                  {accounts.map((a) => (
                    <SelectItem key={a.id} value={a.id ?? ""}>
                      {a.name === serviceNames[a.service] ? a.name : `${a.name} (${serviceNames[a.service]})`}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
            {account && (
              <div className="space-y-2">
                <p id="torrent-client-policy" className="text-sm leading-none font-medium">
                  {t("torrent_clients.sheet.policy", { service: serviceNames[account.service] })}
                </p>
                {moved && !policy && <p className="text-muted-foreground text-xs">{t("torrent_clients.sheet.choose_again")}</p>}
                {/* Above the choice, so a phone shows it before the Save button. */}
                {!policy && (
                  <p className="flex items-start gap-2 text-xs text-warning-text">
                    <TriangleAlert className="mt-px size-3.5 shrink-0" />
                    {t("torrent_clients.sheet.no_choice")}
                  </p>
                )}
                <OptionCards
                  label={t("torrent_clients.sheet.policy", { service: serviceNames[account.service] })}
                  // Nothing is chosen until someone does.
                  value={policy ?? ("" as Policy)}
                  disabled={frozen}
                  className="@xl:grid-cols-1"
                  options={(["strict", "downloads"] as const).map((value) => ({
                    value,
                    title: title(account.service, value),
                    description: t(policyBlurbs[policyId(account.service, value)]),
                  }))}
                  onChange={(value) => set({ downloads: value === "downloads" })}
                />
              </div>
            )}
          </FieldGroup>
        </fieldset>
      )}
    </EditorSheet>
  );
}

/** A password the server makes, unless someone types one. A stored one stays until it is replaced. */
function Password({ existing, saved, value, onChange }: { existing: boolean; saved: string; value: string; onChange: (value: string) => void }) {
  const { t } = useTranslation();
  const kept = value === MASK;
  // An empty password of a saved login asks the server for a new one.
  const renewed = existing && value === "";
  return (
    <Field
      id="torrent-client-password"
      label={t("torrent_clients.password")}
      layout="horizontal"
      hint={
        renewed
          ? t("torrent_clients.sheet.password_renewed")
          : existing
            ? kept
              ? t("torrent_clients.sheet.password_kept")
              : t("torrent_clients.sheet.password_replaced")
            : t("torrent_clients.sheet.password_new")
      }
    >
      <Input
        id="torrent-client-password"
        type="password"
        className="font-mono"
        maxLength={100}
        {...notAPassword}
        // The mask of a saved password. i18next-instrument-ignore-next-line
        placeholder={kept ? "••••••••" : t("torrent_clients.sheet.password_random")}
        value={kept ? "" : value}
        onChange={(e) => onChange(e.target.value || saved)}
      />
      {existing && (
        <Button type="button" variant="outline" size="sm" onClick={() => onChange(renewed || !kept ? MASK : "")}>
          {renewed || !kept ? (
            t("torrent_clients.sheet.password_keep")
          ) : (
            <>
              <KeyRound />
              {t("settings.secret.generate")}
            </>
          )}
        </Button>
      )}
    </Field>
  );
}
