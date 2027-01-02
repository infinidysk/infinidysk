import { useEffect, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Trans, useTranslation } from "react-i18next";
import { CircleAlert, Info, Loader2, Pencil, PlugZap, Plus, RefreshCw, Trash2, TriangleAlert } from "lucide-react";
import { api, body, type Schemas } from "../api/client";
import { useOutdated } from "../connection";
import { useDebridOnly, useUsesTorrents } from "../debrid-accounts";
import { ago } from "../format";
import type { MessageKey } from "../i18n";
import { draftRevision, type Editing, MASK, notAPassword, rebased, staleEntry, StaleSettings, usePatchSettings, useSettings, uuid } from "../settings";
import { cn } from "@/lib/utils";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import {
  ConfirmButton,
  EditorSheet,
  Empty,
  Failure,
  Field,
  FieldGroup,
  IconButton,
  InfoTip,
  Loading,
  ReadFailure,
  SettingsSection,
  Status,
  Toggle,
} from "../ui";

type Arr = Schemas["ArrInstance"];
type ArrStatus = Schemas["ArrInstanceStatus"];

const profiles: Schemas["ArrProfile"][] = ["sonarr", "radarr", "lidarr", "chaptarr", "whisparr", "sportarr", "holyarrs", "scryer"];
/** Types an instance keeps for good: their file ids mean nothing to another Arr. */
const keepsType = (p?: Schemas["ArrProfile"]) => p === "holyarrs" || p === "scryer";
const ports: Record<Schemas["ArrProfile"], number> = {
  sonarr: 8989,
  radarr: 7878,
  lidarr: 8686,
  chaptarr: 8789,
  whisparr: 6969,
  sportarr: 1867,
  holyarrs: 6262,
  scryer: 8080,
};
/** The product name of an Arr type, the same in every language. */
const typeName = (p: Schemas["ArrProfile"]) => (p === "holyarrs" ? "HolyArrs" : p[0]!.toUpperCase() + p.slice(1));

/** Those that cannot be asked to test a torrent client, so nothing shows which login they use. */
const hidesLogin = (p: Schemas["ArrProfile"]) => p === "sportarr" || p === "holyarrs" || p === "scryer";

/** The Arr list; each change saves at once, like Providers. */
export function ArrInstances({ title, description }: { title: string; description: string }) {
  const { t } = useTranslation();
  const settings = useSettings();
  const save = usePatchSettings();
  const client = useQueryClient();
  const [editing, setEditing] = useState<Editing<Arr> | null>(null);
  const status = useQuery({
    queryKey: ["arr-status"],
    queryFn: () => body(api.GET("/api/v1/arr/status")),
    refetchInterval: 5000,
  });

  const outdated = useOutdated();

  // A failed refresh keeps the cached settings, and with them an open editor. Settings shows the error above.
  if (!settings.data)
    return (
      <SettingsSection title={title} description={description}>
        {settings.isError ? <Failure error={settings.error} /> : <Loading />}
      </SettingsSection>
    );

  const view = settings.data;
  const locked = view.locked.some((l) => l === "arr_instances" || l.startsWith("arr_instances."));
  const arr = view.settings.arr_instances;
  const now = arr.find((a) => a.id === editing?.initial.id);
  if (editing && !editing.saved && !editing.stored && now) setEditing({ ...editing, stored: true });
  const stale = editing && !save.isPending ? staleEntry(editing, now) : null;
  // Only the list, on the revision it was read at: a stale page must not revert the
  // provider proxy or any other setting saved elsewhere.
  const store = (next: Arr[]) => save.mutate({ revision: view.revision, changes: { arr_instances: next } });
  const onSave = (a: Arr) => {
    if (!editing) return;
    const revision = draftRevision(editing, a.api_key !== editing.initial.api_key, view.revision);
    const next = editing.saved ? arr.map((x) => (x.id === a.id ? a : x)) : [...arr, a];
    save.mutate({ revision, changes: { arr_instances: next } }, {
      onSuccess: () => setEditing((current) => (current?.initial === editing.initial ? null : current)),
      onError: (error) => {
        if (!(error instanceof StaleSettings)) return;
        setEditing((current) => (current?.initial === editing.initial ? rebased(current, client) : current));
      },
    });
  };
  const add = () => {
    save.reset();
    setEditing({
      initial: { id: uuid(), name: "", profile: "sonarr", url: "", api_key: "", enabled: true },
      saved: false,
      revision: view.revision,
    });
  };
  const addButton = (variant: "default" | "outline") => (
    <Button variant={variant} disabled={locked} onClick={add}>
      <Plus />
      {t("arr.add")}
    </Button>
  );

  return (
    <SettingsSection title={title} description={description} actions={addButton("default")}>
      {locked && (
        <Alert>
          <Info />
          <AlertDescription>{t("arr.locked")}</AlertDescription>
        </Alert>
      )}
      <ReadFailure query={status} />
      {save.isError && editing === null && <Failure error={save.error} />}
      {arr.length === 0 ? (
        <Empty title={t("arr.empty.title")} action={!locked && addButton("outline")}>
          {t("arr.empty.purpose")}
        </Empty>
      ) : (
        <ul className="bg-card divide-y rounded-lg border">
          {arr.map((a) => (
            <li key={a.id} className="flex items-start gap-3 px-3 py-2.5">
              <div className={a.enabled === false ? "min-w-0 flex-1 opacity-60" : "min-w-0 flex-1"}>
                <div className="flex items-center gap-2">
                  <span className="truncate font-medium">{a.name}</span>
                  {/* An instance named after its type says it once. */}
                  {a.name.toLowerCase() !== a.profile && <Badge variant="secondary">{typeName(a.profile)}</Badge>}
                  {a.enabled === false && <Badge variant="outline">{t("common.disabled")}</Badge>}
                </div>
                <div className="text-muted-foreground truncate font-mono text-xs">{a.url}</div>
                {a.enabled !== false && <Summary profile={a.profile} status={status.data?.instances.find((s) => s.id === a.id)} old={outdated || status.isError} />}
              </div>
              <div className="flex shrink-0 gap-2 max-sm:[&_button]:size-9">
                <IconButton
                  // Not `disabled`: a sheet cancelled while its save runs gives focus back to this button.
                  aria-disabled={save.isPending}
                  className="aria-disabled:opacity-50"
                  label={locked ? t("arr.view", { name: a.name }) : t("arr.edit", { name: a.name })}
                  onClick={() => {
                    if (save.isPending) return;
                    save.reset();
                    setEditing({ initial: a, saved: true, revision: view.revision });
                  }}
                >
                  <Pencil />
                </IconButton>
                {!locked && (
                  <ConfirmButton
                    icon={<Trash2 />}
                    label={t("arr.remove.label", { name: a.name })}
                    title={t("arr.remove.title", { name: a.name })}
                    message={a.profile === "scryer" ? t("arr.remove.message_scryer") : t("arr.remove.effect")}
                    confirm={t("common.remove")}
                    onConfirm={() => store(arr.filter((x) => x.id !== a.id))}
                  />
                )}
              </div>
            </li>
          ))}
        </ul>
      )}
      <ArrSheet
        arr={editing?.initial ?? null}
        existing={!!editing?.saved}
        stale={stale}
        locked={locked}
        status={status.data?.instances.find((s) => s.id === editing?.initial.id)}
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

/** One line on what discovery last found: connection, SABnzbd clients pointing here, webhook trouble. `old`: it could not be renewed. */
function Summary({ profile, status, old }: { profile: Arr["profile"]; status?: ArrStatus; old: boolean }) {
  const { t } = useTranslation();
  const debridOnly = useDebridOnly();
  // Such an Arr may send torrents here all the same.
  const unseen = debridOnly && hidesLogin(profile);
  if (!status) return null;
  if (status.checked_at_ms == null)
    return (
      <Status tone="muted" className="text-xs">
        {t("arr.checking")}
      </Status>
    );
  if (status.error)
    return (
      <div className="flex min-w-0 items-center gap-2 text-xs">
        <Status tone={old ? "muted" : "destructive"}>{t("arr.not_connected")}</Status>
        <span lang="en" className="text-muted-foreground truncate">
          {status.error}
        </span>
        <Retry size="xs" />
      </div>
    );
  const here = status.clients.filter((c) => c.binding === "verified").length + status.torrent_clients.filter((c) => c.login).length;
  const webhook = status.webhook_error
    ? t("arr.issue.webhook_missing")
    : status.delivery_error
      ? t("arr.issue.delivery_failed")
      : null;
  const issue = webhook ?? (status.warnings.length > 0 ? t("arr.issue.setting") : null);
  const missing = unseen ? null : profile === "scryer" ? t("arr.clients.none_here_scryer") : debridOnly ? t("arr.clients.none_here_torrents") : t("arr.clients.none_here");
  return (
    <div className="flex min-w-0 items-start gap-2 text-xs">
      <Status tone={old ? "muted" : issue || (here === 0 && missing) ? "warning" : "success"}>{t("arr.connected")}</Status>
      <span className="text-muted-foreground min-w-0 text-pretty">
        {[here > 0 ? t("arr.clients.here", { count: here }) : missing, issue].filter(Boolean).join(" · ")}
      </span>
    </div>
  );
}

/** Checks every Arr again now, instead of waiting for the next automatic retry. */
function Retry({ size }: { size: "xs" | "sm" }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const retry = useMutation({
    mutationFn: () => body(api.POST("/api/v1/arr/discover")),
    // Discovery runs in the background; give it a moment before reading the result.
    onSuccess: () => setTimeout(() => void client.invalidateQueries({ queryKey: ["arr-status"] }), 1500),
  });
  return (
    <>
      <Button type="button" variant="outline" size={size} className="shrink-0" disabled={retry.isPending} onClick={() => retry.mutate()}>
        {retry.isPending ? <Loader2 className="animate-spin" /> : <RefreshCw />}
        {t("arr.retry")}
      </Button>
      {retry.isError && (
        <span role="alert" lang="en" className="text-destructive text-xs">
          {retry.error.message}
        </span>
      )}
    </>
  );
}

type Side = "radarr" | "sonarr";

function sideOf(url: string): Side | undefined {
  try {
    return /\/(sonarr|radarr)\/*$/.exec(new URL(url).pathname)?.[1] as Side | undefined;
  } catch {
    return undefined;
  }
}

function endpoint(url: string, side: Side) {
  const base = url.replace(/\/+$/, "");
  return base && !sideOf(base) ? `${base}/${side}` : url;
}

/** Add, edit or (when locked) view one Arr instance. */
function ArrSheet({
  arr,
  existing,
  stale,
  locked,
  status,
  error,
  saving,
  onSave,
  onClose,
}: {
  arr: Arr | null;
  existing: boolean;
  /** Whether the saved instance changed or was removed since the sheet opened. */
  stale: "changed" | "removed" | null;
  locked: boolean;
  status?: ArrStatus;
  error: Error | null;
  saving: boolean;
  onSave: (arr: Arr) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [draft, setDraft] = useState<Arr | null>(arr);
  const [side, setSide] = useState<Side>("radarr");
  useEffect(() => {
    setDraft(arr);
    setSide(sideOf(arr?.url ?? "") ?? "radarr");
  }, [arr]);
  const holy = draft?.profile === "holyarrs";
  const fixedHoly = existing && arr?.profile === "holyarrs";
  const scryer = draft?.profile === "scryer";
  const fixedType = existing && keepsType(arr?.profile);
  const candidate = draft && holy ? { ...draft, url: endpoint(draft.url, side) } : draft;
  // An open select menu is outside the fieldset, so `frozen` stops it here.
  const set = (patch: Partial<Arr>) => !frozen && setDraft((d) => (d ? { ...d, ...patch } : d));
  const isNew = arr !== null && !existing;
  // Closing on success would drop an edit made while the save runs.
  const frozen = locked || saving || !!stale;

  return (
    <EditorSheet
      open={arr !== null}
      title={isNew ? t("arr.sheet.title_add") : locked ? (arr?.name ?? "") : t("arr.sheet.title_edit", { name: arr?.name })}
      description={locked ? t("arr.sheet.description_locked") : holy ? t("arr.sheet.holyarrs") : scryer ? t("arr.sheet.scryer") : t("arr.sheet.purpose")}
      dirty={JSON.stringify(candidate) !== JSON.stringify(arr)}
      saving={saving}
      error={error}
      stale={stale ? (stale === "removed" ? t("arr.sheet.removed") : t("arr.sheet.stale")) : undefined}
      submit={isNew ? t("arr.sheet.submit_add") : t("common.save_changes")}
      readOnly={locked}
      onSubmit={() => candidate && !frozen && onSave(candidate)}
      onClose={onClose}
    >
      {draft && (
        <>
          <fieldset disabled={frozen} className="space-y-4">
            <Field
              id="arr-type"
              label={t("arr.sheet.type")}
              hint={fixedHoly ? t("arr.sheet.fixed_hint") : fixedType ? t("arr.sheet.fixed_type_hint") : undefined}
              layout="horizontal"
            >
              <Select
                disabled={fixedType || frozen}
                value={draft.profile}
                onValueChange={(profile) => {
                  if (profile === "holyarrs") setSide(sideOf(draft.url) ?? "radarr");
                  set({ profile: profile as Arr["profile"] });
                }}
              >
                <SelectTrigger id="arr-type" className="w-full">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {profiles.map((p) => (
                    <SelectItem key={p} value={p} disabled={existing && p !== arr?.profile && keepsType(p)}>
                      {typeName(p)}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
            {holy && (
              <Field id="arr-side" label={t("arr.sheet.library")} layout="horizontal">
                <Select
                  disabled={fixedHoly || frozen}
                  value={side}
                  onValueChange={(value) => {
                    if (value !== "radarr" && value !== "sonarr") return;
                    setSide(value);
                    set({
                      url: sideOf(draft.url) ? draft.url.replace(/\/(sonarr|radarr)\/*$/, `/${value}`) : draft.url,
                      api_key: "",
                    });
                  }}
                >
                  <SelectTrigger id="arr-side" className="w-full">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="radarr">{t("arr.sheet.movies")}</SelectItem>
                    <SelectItem value="sonarr">{t("arr.sheet.shows")}</SelectItem>
                  </SelectContent>
                </Select>
              </Field>
            )}
            <Field id="arr-name" label={t("arr.sheet.name")} layout="horizontal">
              <Input id="arr-name" required value={draft.name} onChange={(e) => set({ name: e.target.value })} />
            </Field>
            <Field id="arr-url" label={t("arr.sheet.url")} layout="horizontal">
              <Input
                id="arr-url"
                type="url"
                className="font-mono"
                placeholder={holy ? `http://holyarrs:${ports.holyarrs}/${side}` : `http://${draft.profile}:${ports[draft.profile]}`}
                required
                value={draft.url}
                onChange={(e) => {
                  const url = e.target.value.trim();
                  const pasted = sideOf(url);
                  if (holy && pasted && !fixedHoly && pasted !== side) {
                    setSide(pasted);
                    set({ url, api_key: "" });
                  } else {
                    set({ url });
                  }
                }}
              />
            </Field>
            {holy && (
              <p className="text-muted-foreground break-words text-xs">
                {side === "radarr" ? t("arr.sheet.movies_key") : t("arr.sheet.shows_key")}
              </p>
            )}
            {scryer && <p className="text-muted-foreground text-xs break-words">{t("arr.sheet.scryer_key")}</p>}
            <Field id="arr-key" label={t("arr.sheet.api_key")} layout="horizontal">
              <Input
                id="arr-key"
                type="password"
                className="font-mono"
                {...notAPassword}
                // The mask of a saved key. i18next-instrument-ignore-next-line
                placeholder={draft.api_key === MASK ? "••••••••" : undefined}
                required={draft.api_key !== MASK}
                value={draft.api_key === MASK ? "" : draft.api_key}
                onChange={(e) => set({ api_key: e.target.value || (existing && arr?.api_key === MASK ? MASK : "") })}
              />
            </Field>
            <Toggle
              id="arr-enabled"
              label={t("common.enabled")}
              disabled={frozen}
              checked={draft.enabled ?? true}
              onChange={(enabled) => set({ enabled })}
            />
          </fieldset>
          {!stale && candidate && <ArrTest key={`${candidate.profile}|${candidate.url}|${candidate.api_key}`} arr={candidate} />}
          {existing && draft.enabled !== false && status && (
            <FieldGroup title={t("arr.sheet.discovered")}>
              <Discovered profile={draft.profile} status={status} />
            </FieldGroup>
          )}
        </>
      )}
    </EditorSheet>
  );
}

// Remounted (keyed) when the type, URL or key changes, so a stale result never shows.
function ArrTest({ arr }: { arr: Arr }) {
  const { t } = useTranslation();
  const test = useMutation({ mutationFn: () => body(api.POST("/api/v1/arr/test", { body: arr })) });
  const result = test.data;
  const failed = test.error?.message ?? result?.error;
  return (
    <div className="flex flex-wrap items-center gap-3">
      <Button
        type="button"
        variant="outline"
        disabled={test.isPending || !arr.url || !arr.api_key}
        onClick={() => test.mutate()}
      >
        {test.isPending ? <Loader2 className="animate-spin" /> : <PlugZap />}
        {t("common.test_connection")}
      </Button>
      {failed ? (
        <p lang="en" className="text-destructive flex items-start gap-2">
          <CircleAlert className="mt-0.5 size-4 shrink-0" />
          {failed}
        </p>
      ) : (
        result && (
          <Status tone="success">
            {t("arr.connected")}
            {result.version && <span className="text-muted-foreground font-mono">{`v${result.version}`}</span>}
          </Status>
        )
      )}
    </div>
  );
}

const bindingVariants: Record<Schemas["ArrBinding"], "secondary" | "outline"> = {
  verified: "secondary",
  unverified: "outline",
  other: "outline",
};

const bindingLabels: Record<Schemas["ArrBinding"], MessageKey> = {
  verified: "arr.binding.verified",
  unverified: "arr.binding.unverified",
  other: "arr.binding.other",
};

const bindingAbout: Record<Schemas["ArrBinding"], MessageKey> = {
  verified: "arr.binding_about.verified",
  unverified: "arr.binding_about.unverified",
  other: "arr.binding_about.other",
};

const bindingHints: Record<Schemas["ArrBinding"], MessageKey> = {
  verified: "arr.binding_hint.verified",
  unverified: "arr.binding_hint.unverified",
  other: "arr.binding_hint.other",
};

// What discovery last found for one saved Arr: its SABnzbd clients and which point here.
function Discovered({ profile, status }: { profile: Arr["profile"]; status: ArrStatus }) {
  const { t } = useTranslation();
  const debridOnly = useDebridOnly();
  const torrents = useUsesTorrents() || status.torrent_clients.length > 0;
  const logins = useSettings().data?.settings.torrents.clients;
  if (status.checked_at_ms == null) {
    return (
      <p className="text-muted-foreground flex items-center gap-2">
        <Loader2 className="size-4 animate-spin" />
        {t("arr.discovered.looking")}
      </p>
    );
  }
  return (
    <div className="space-y-2">
      <p className="flex flex-wrap items-center gap-x-2">
        <Status tone={status.error ? "destructive" : "success"}>{status.error ? t("arr.not_connected") : t("arr.connected")}</Status>
        {status.version && <span className="text-muted-foreground font-mono">{`v${status.version}`}</span>}
        <span className="text-muted-foreground">· {t("arr.discovered.checked", { when: ago(status.checked_at_ms) })}</span>
      </p>
      {status.error && (
        <div className="flex flex-wrap items-start justify-between gap-2">
          <p lang="en" className="text-destructive flex items-start gap-2">
            <CircleAlert className="mt-0.5 size-4 shrink-0" />
            {status.error}
          </p>
          <Retry size="sm" />
        </div>
      )}
      {/* Without Usenet nothing is missing when it has no SABnzbd client. */}
      {(status.clients.length > 0 || (!status.error && !debridOnly)) && (
        <p className="text-muted-foreground">{profile === "scryer" ? t("arr.discovered.clients_scryer") : t("arr.discovered.clients")}</p>
      )}
      {status.clients.length === 0 && !status.error && !debridOnly && <p>{profile === "scryer" ? t("arr.discovered.none_scryer") : t("arr.discovered.none")}</p>}
      {status.clients.length > 0 && (
        <ul className="divide-y rounded-md border">
          {status.clients.map((c) => (
            <li key={c.name} className="flex items-center justify-between gap-2 px-3 py-2">
              <span className="min-w-0 break-words">
                {c.name}
                <span className={cn("text-muted-foreground ml-2 font-mono", c.categories.length > 0 && "break-all")}>{c.categories.join(", ") || t("arr.discovered.no_category")}</span>
              </span>
              <span className="flex shrink-0 items-center gap-1.5">
                <Badge variant={bindingVariants[c.binding]}>{t(bindingLabels[c.binding])}</Badge>
                <InfoTip label={t(bindingAbout[c.binding])}>{t(bindingHints[c.binding])}</InfoTip>
              </span>
            </li>
          ))}
        </ul>
      )}
      {torrents && (status.torrent_clients.length > 0 || !status.error) && (
        <>
          <p className="text-muted-foreground">{t("arr.discovered.torrent_clients")}</p>
          {status.torrent_clients.length === 0 && <p>{hidesLogin(profile) ? t("arr.discovered.torrent_unseen") : t("arr.discovered.torrent_none")}</p>}
          {status.torrent_clients.length > 0 && (
            <ul className="divide-y rounded-md border">
              {status.torrent_clients.map((c) => (
                <li key={c.name} className="flex items-center justify-between gap-2 px-3 py-2">
                  <span className="min-w-0 break-words">
                    {c.name}
                    <span className={cn("text-muted-foreground ml-2 font-mono", c.categories.length > 0 && "break-all")}>{c.categories.join(", ") || t("arr.discovered.no_category")}</span>
                  </span>
                  {c.login ? (
                    // A long name of the login shortens; its row stays inside the sheet.
                    <Badge variant="secondary" className="max-w-1/2 shrink">
                      <span className="truncate">{t("arr.discovered.login", { name: logins?.find((l) => l.id === c.login)?.name ?? "–" })}</span>
                    </Badge>
                  ) : (
                    <span className="flex shrink-0 items-center gap-1.5">
                      <Badge variant="outline">{t("arr.discovered.login_unknown")}</Badge>
                      <InfoTip label={t("arr.discovered.login_about")}>{t("arr.discovered.login_hint")}</InfoTip>
                    </span>
                  )}
                </li>
              ))}
            </ul>
          )}
        </>
      )}
      {status.warnings.map((w) => (
        <p key={w} lang="en" className="flex items-start gap-2 text-warning-text">
          <TriangleAlert className="mt-0.5 size-4 shrink-0" />
          {w}
        </p>
      ))}
      <Webhook status={status} />
    </div>
  );
}

// Our webhook on the Arr; missed deliveries are only a warning since reconciliation covers them.
function Webhook({ status }: { status: ArrStatus }) {
  const { t } = useTranslation();
  if (status.webhook_error) {
    return (
      <p className="flex items-start gap-2 text-warning-text">
        <TriangleAlert className="mt-0.5 size-4 shrink-0" />
        <span>
          <Trans
            i18nKey="arr.webhook.missing"
            values={{ error: status.webhook_error }}
            components={{ server: <span lang="en" /> }}
          />
        </span>
      </p>
    );
  }
  if (!status.webhook_url) return null;
  return (
    <div className="text-muted-foreground space-y-1">
      <p className="truncate" title={status.webhook_url}>
        <Trans i18nKey="arr.webhook.url" values={{ url: status.webhook_url }} components={{ code: <span className="font-mono" /> }} />
      </p>
      {status.delivery_error ? (
        <p className="flex items-start gap-2 text-warning-text">
          <TriangleAlert className="mt-0.5 size-4 shrink-0" />
          <span>
            <Trans
              i18nKey="arr.webhook.delivery_failed"
              values={{ error: status.delivery_error }}
              components={{ server: <span lang="en" /> }}
            />
          </span>
        </p>
      ) : (
        <p>
          {status.delivery_at_ms != null
            ? t("arr.webhook.delivered", { when: ago(status.delivery_at_ms) })
            : t("arr.webhook.no_deliveries")}
        </p>
      )}
    </div>
  );
}
