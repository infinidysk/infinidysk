import { useEffect, useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Trans, useTranslation } from "react-i18next";
import { CircleAlert, Loader2, PlugZap } from "lucide-react";
import { api, body, type Schemas } from "../api/client";
import { MASK, useSettings, uuid } from "../settings";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Select, SelectContent, SelectItem, SelectSeparator, SelectTrigger, SelectValue } from "@/components/ui/select";
import { AdvancedSettings, EditorSheet, Field, FieldGroup, hasInvalidNumber, NumberInput, Status, Toggle } from "../ui";

type Provider = Schemas["Provider"];
type Catalog = Schemas["Catalog"];
type Quota = Schemas["Quota"];

/** Select values cannot be empty; these stand in for "no profile" and "no backbone". */
const CUSTOM = "__custom";
const NONE = "__none";
const PIPELINE_DEPTH = 4;

/** The fields a login check depends on. */
const loginOf = (p: Provider) => JSON.stringify([p.profile, p.hostname, p.port, p.tls, p.username, p.password]);

export function blankProvider(): Provider {
  return {
    id: uuid(),
    name: "",
    profile: null,
    hostname: "",
    port: 563,
    tls: true,
    username: "",
    password: "",
    max_connections: 10,
    pipeline_depth: PIPELINE_DEPTH,
    priority: 0,
    backbone: null,
    enabled: true,
    quota: null,
  };
}

/** Add or edit one provider. Catalog providers take hostname, port and backbone from the profile. */
export function ProviderSheet({
  provider,
  existing,
  stale,
  catalog,
  error,
  saving,
  onCheck,
  onSuperseded,
  onSave,
  onClose,
}: {
  provider: Provider | null;
  existing: boolean;
  /** Whether the saved provider changed or was removed since the sheet opened. */
  stale: "changed" | "removed" | null;
  catalog: Catalog;
  error: Error | null;
  saving: boolean;
  /** Save starts with a login check, so the error of an earlier save no longer counts. */
  onCheck: () => void;
  /** The settings changed during the login check, and the sheet tells the user. */
  onSuperseded: () => void;
  onSave: (provider: Provider) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const [draft, setDraft] = useState<Provider | null>(provider);
  // The settings revision also changes when a masked proxy password is rotated.
  const check = useMutation({
    mutationFn: ({ provider: p }: { provider: Provider; revision: string }) => body(api.POST("/api/v1/providers/check", { body: p })),
  });
  const [blocked, setBlocked] = useState<string | null>(null);
  // The login whose check was set aside because the settings changed meanwhile.
  const [superseded, setSuperseded] = useState<string | null>(null);
  // A new provider starts with nothing picked, so the catalog comes before a custom server.
  const [picked, setPicked] = useState(existing);
  // Submitted with nothing picked. The error goes on the visible Provider control, not the hidden native select.
  const [unpicked, setUnpicked] = useState(false);
  const settings = useSettings().data;
  const proxied = !!settings?.settings.network.provider_proxy.enabled;
  const revision = settings?.revision;
  const queryClient = useQueryClient();
  const { reset } = check;
  useEffect(() => {
    setDraft(provider);
    setBlocked(null);
    setSuperseded(null);
    setPicked(existing);
    setUnpicked(false);
    reset();
  }, [provider, existing, reset]);

  // An open select menu is outside the fieldset, so `frozen` stops it here.
  const set = (patch: Partial<Provider>) => !frozen && setDraft((d) => (d ? { ...d, ...patch } : d));
  const profile = catalog.profiles.find((p) => p.id === draft?.profile);
  const server = profile?.servers.find((s) => s.hostname === draft?.hostname);
  const backbone = profile ? server?.backbone : draft?.backbone;
  const backboneName = catalog.backbones.find((b) => b.id === backbone)?.name;
  const isNew = provider !== null && !existing;
  const dirty = JSON.stringify(draft) !== JSON.stringify(provider);

  // A result for other login fields, or through another saved proxy route, is stale.
  const current =
    draft && check.variables && check.variables.revision === revision && loginOf(check.variables.provider) === loginOf(draft) ? check : null;
  const failed = current?.error?.message ?? current?.data?.error;
  // Save checks the login first and marks it as blocked until that passes; Test connection does not.
  const submitting = saving || (check.isPending && blocked !== null);
  // Closing on success would drop an edit made while the save runs.
  const frozen = submitting || !!stale;
  const showBlocked = !!draft && !!failed && blocked === loginOf(draft);

  const submit = () => {
    if (!draft || !revision || frozen) return;
    if (!picked) {
      setUnpicked(true);
      document.getElementById("profile")?.focus();
      return;
    }
    const changed = isNew || !provider || loginOf(draft) !== loginOf(provider);
    const verified = current?.isSuccess && !current.data.error;
    setSuperseded(null);
    if (!draft.enabled || !changed || verified) return onSave(draft);
    setBlocked(loginOf(draft));
    onCheck();
    check.mutate({ provider: draft, revision }, {
      onSettled: (result, _error, sent) => {
        const latest = queryClient.getQueryData<Schemas["SettingsView"]>(["settings"]);
        // Also after a failed check: its result is stale, so nothing else would tell that the save stopped.
        if (sent.revision !== latest?.revision) {
          setSuperseded(loginOf(sent.provider));
          onSuperseded();
        } else if (result && !result.error) onSave(draft);
      },
    });
  };

  return (
    <EditorSheet
      open={provider !== null}
      title={isNew ? t("providers.sheet.title_add") : t("providers.sheet.title_edit", { name: provider?.name })}
      description={isNew ? t("providers.sheet.description_add") : t("providers.sheet.description_edit")}
      dirty={dirty}
      saving={saving || check.isPending}
      error={error}
      stale={stale ? (stale === "removed" ? t("providers.sheet.removed") : t("providers.sheet.stale")) : undefined}
      notice={
        draft && superseded === loginOf(draft) && !showBlocked ? (
          <Alert variant="destructive">
            <CircleAlert />
            <AlertDescription>{t("providers.sheet.superseded")}</AlertDescription>
          </Alert>
        ) : (
          showBlocked && (
            <Alert variant="destructive">
              <CircleAlert />
              <AlertDescription>
                <p>
                  <Trans
                    i18nKey="providers.sheet.login_failed"
                    values={{ error: failed }}
                    components={{ server: <span lang="en" /> }}
                  />
                </p>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  className="mt-2"
                  disabled={saving}
                  onClick={(e) => draft && !hasInvalidNumber(e.currentTarget.form) && onSave(draft)}
                >
                  {isNew ? t("providers.sheet.add_anyway") : t("providers.sheet.save_anyway")}
                </Button>
              </AlertDescription>
            </Alert>
          )
        )
      }
      submit={isNew ? t("providers.sheet.submit_add") : t("common.save_changes")}
      onSubmit={submit}
      onClose={onClose}
    >
      {draft && (
        <fieldset disabled={frozen} className="min-w-0 space-y-6">
          <FieldGroup title={t("providers.sheet.group.server")}>
            <Field
              id="profile"
              label={t("providers.sheet.profile")}
              layout="horizontal"
              error={unpicked && !picked ? <span role="alert">{t("providers.sheet.profile_required")}</span> : undefined}
            >
              <Select
                value={picked ? (draft.profile ?? CUSTOM) : ""}
                onValueChange={(value) => {
                  const next = catalog.profiles.find((p) => p.id === value);
                  setPicked(true);
                  set(
                    next
                      ? { profile: next.id, hostname: next.servers[0]?.hostname ?? "", port: next.servers[0]?.port ?? 563, tls: true, backbone: null }
                      : { profile: null, hostname: "", backbone: null },
                  );
                }}
              >
                <SelectTrigger id="profile" className="w-full">
                  <SelectValue placeholder={t("providers.sheet.profile_placeholder")} />
                </SelectTrigger>
                <SelectContent>
                  {catalog.profiles.map((p) => (
                    <SelectItem key={p.id} value={p.id}>
                      {p.name}
                    </SelectItem>
                  ))}
                  <SelectSeparator />
                  <SelectItem value={CUSTOM}>{t("providers.sheet.custom")}</SelectItem>
                </SelectContent>
              </Select>
              {profile && (
                <div className="flex flex-wrap items-center justify-between gap-x-3 text-xs">
                  <span className="text-muted-foreground font-mono break-all">
                    {/* Technical values: host, port, protocol and backbone. i18next-instrument-ignore-next-line */}
                    {draft.hostname}:{draft.port} · TLS{backboneName && ` · ${backboneName}`}
                  </span>
                  <Button
                    type="button"
                    variant="link"
                    size="sm"
                    className="relative h-auto p-0 text-xs after:absolute after:inset-x-0 after:-inset-y-1.5"
                    onClick={() => set({ profile: null, backbone: backbone ?? null })}
                  >
                    {t("providers.sheet.use_custom")}
                  </Button>
                </div>
              )}
            </Field>

            {profile && profile.servers.length > 1 && (
              <Field id="server" label={t("providers.sheet.server")} layout="horizontal">
                <Select
                  value={draft.hostname}
                  onValueChange={(hostname) => set({ hostname, port: profile.servers.find((s) => s.hostname === hostname)?.port ?? draft.port })}
                >
                  <SelectTrigger id="server" className="w-full">
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    {profile.servers.map((s) => (
                      <SelectItem key={s.hostname} value={s.hostname}>
                        {s.hostname}
                        {s.region ? ` (${s.region})` : ""}
                      </SelectItem>
                    ))}
                  </SelectContent>
                </Select>
              </Field>
            )}

            {picked && !profile && (
              <>
                <Field id="hostname" label={t("providers.sheet.hostname")} layout="horizontal">
                  <Input
                    id="hostname"
                    required
                    // An example host name. i18next-instrument-ignore-next-line
                    placeholder="news.example.com"
                    value={draft.hostname}
                    onChange={(e) => set({ hostname: e.target.value.trim() })}
                  />
                </Field>
                <Field id="port" label={t("providers.sheet.port")} layout="horizontal">
                  <NumberInput id="port" className="w-28" min={1} max={65535} value={draft.port} onChange={(port) => set({ port })} />
                </Field>
                <Toggle id="tls" label={t("providers.sheet.tls")} disabled={frozen} checked={draft.tls} onChange={(tls) => set({ tls })} />
                <Field
                  id="backbone"
                  label={t("providers.sheet.backbone")}
                  layout="horizontal"
                  hint={t("providers.sheet.backbone_hint")}
                >
                  <Select value={backbone ?? NONE} onValueChange={(value) => set({ backbone: value === NONE ? null : value })}>
                    <SelectTrigger id="backbone" className="w-full">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value={NONE}>{t("providers.sheet.backbone_none")}</SelectItem>
                      <SelectSeparator />
                      {catalog.backbones.map((b) => (
                        <SelectItem key={b.id} value={b.id}>
                          {b.name}
                        </SelectItem>
                      ))}
                    </SelectContent>
                  </Select>
                </Field>
              </>
            )}
          </FieldGroup>

          <FieldGroup title={t("providers.sheet.group.account")}>
            <Field id="name" label={t("providers.sheet.name")} layout="horizontal">
              <Input
                id="name"
                placeholder={profile?.name ?? draft.hostname}
                value={draft.name}
                onChange={(e) => set({ name: e.target.value })}
              />
            </Field>
            <Field id="username" label={t("providers.sheet.username")} layout="horizontal">
              <Input id="username" autoComplete="off" value={draft.username} onChange={(e) => set({ username: e.target.value })} />
            </Field>
            <Field id="password" label={t("providers.sheet.password")} layout="horizontal">
              <Input
                id="password"
                type="password"
                autoComplete="new-password"
                // The mask of a saved password. i18next-instrument-ignore-next-line
                placeholder={draft.password === MASK ? "••••••••" : ""}
                value={draft.password === MASK ? "" : draft.password}
                onChange={(e) => set({ password: e.target.value || (isNew ? "" : MASK) })}
              />
            </Field>
            <div className="flex flex-wrap items-center gap-3">
              <Button
                type="button"
                variant="outline"
                disabled={check.isPending || !draft.hostname || !revision}
                aria-describedby={!draft.hostname ? "provider-test-needs" : undefined}
                onClick={(e) => {
                  if (hasInvalidNumber(e.currentTarget.form)) return;
                  setBlocked(null);
                  if (revision) check.mutate({ provider: draft, revision });
                }}
              >
                {check.isPending ? <Loader2 className="animate-spin" /> : <PlugZap />}
                {t("common.test_connection")}
              </Button>
              {/* Always mounted, so screen readers announce a result that appears in it. */}
              <span role="status">
                {current && !current.isPending && !showBlocked && !failed && (
                  <Status tone="success">{t("providers.sheet.logged_in")}</Status>
                )}
              </span>
              {current && !current.isPending && !showBlocked && failed && (
                <p role="alert" lang="en" className="text-destructive flex min-w-0 items-start gap-2 break-words">
                  <CircleAlert className="mt-0.5 size-4 shrink-0" />
                  {failed}
                </p>
              )}
            </div>
            {!draft.hostname && (
              <p id="provider-test-needs" className="text-muted-foreground text-xs">
                {t("providers.sheet.test_needs_server")}
              </p>
            )}
            {proxied && <p className="text-muted-foreground text-xs">{t("providers.sheet.test_proxied")}</p>}
          </FieldGroup>

          <FieldGroup title={t("providers.sheet.group.connections")}>
            <Field id="connections" label={t("providers.sheet.connections")} layout="horizontal" hint={t("providers.sheet.connections_hint")}>
              <NumberInput
                id="connections"
                className="w-28"
                min={1}
                max={1000}
                value={draft.max_connections}
                onChange={(max_connections) => set({ max_connections })}
              />
            </Field>
            <Toggle id="enabled" label={t("common.enabled")} disabled={frozen} checked={draft.enabled} onChange={(enabled) => set({ enabled })} />
          </FieldGroup>

          <FieldGroup title={t("providers.sheet.group.quota")}>
            <Toggle
              id="quota"
              label={t("providers.sheet.quota")}
              hint={
                draft.quota
                  ? draft.quota.period === "monthly"
                    ? t("providers.sheet.quota_hint_monthly")
                    : t("providers.sheet.quota_hint_block")
                  : t("providers.sheet.quota_hint_off")
              }
              disabled={frozen}
              checked={!!draft.quota}
              onChange={(on) => set({ quota: on ? { gb: 1000, period: "monthly", reset_day: 1 } : null })}
            />
            {draft.quota && (
              <>
                <Field id="quota-gb" label={t("providers.sheet.quota_gb")} layout="horizontal">
                  <NumberInput
                    id="quota-gb"
                    className="w-28"
                    min={1}
                    value={draft.quota.gb}
                    onChange={(gb) => draft.quota && set({ quota: { ...draft.quota, gb } })}
                  />
                </Field>
                <Field id="quota-period" label={t("providers.sheet.quota_period")} layout="horizontal">
                  <Select
                    value={draft.quota.period}
                    onValueChange={(value) => {
                      if (!draft.quota) return;
                      const period = value as Quota["period"];
                      // Another period hides the reset day, so it must be one the server takes.
                      const reset_day = Math.min(31, Math.max(1, Math.trunc(draft.quota.reset_day || 1)));
                      set({ quota: { ...draft.quota, period, reset_day } });
                    }}
                  >
                    <SelectTrigger id="quota-period" className="w-36">
                      <SelectValue />
                    </SelectTrigger>
                    <SelectContent>
                      <SelectItem value="monthly">{t("providers.sheet.period_monthly")}</SelectItem>
                      <SelectItem value="block">{t("providers.sheet.period_block")}</SelectItem>
                    </SelectContent>
                  </Select>
                </Field>
                {draft.quota.period === "monthly" && (
                  <Field id="quota-day" label={t("providers.sheet.reset_day")} layout="horizontal">
                    <NumberInput
                      id="quota-day"
                      className="w-28"
                      min={1}
                      max={31}
                      value={draft.quota.reset_day ?? 1}
                      onChange={(reset_day) => draft.quota && set({ quota: { ...draft.quota, reset_day } })}
                    />
                  </Field>
                )}
              </>
            )}
          </FieldGroup>

          <AdvancedSettings
            summary={t("providers.sheet.advanced")}
            fields={{ pipeline: { changed: draft.pipeline_depth !== PIPELINE_DEPTH, reset: () => set({ pipeline_depth: PIPELINE_DEPTH }) } }}
          >
            <Field id="pipeline" label={t("providers.sheet.pipeline")} layout="horizontal" hint={t("providers.sheet.pipeline_effect")}>
              <NumberInput
                id="pipeline"
                className="w-28"
                min={1}
                max={16}
                value={draft.pipeline_depth}
                onChange={(pipeline_depth) => set({ pipeline_depth })}
              />
            </Field>
          </AdvancedSettings>
        </fieldset>
      )}
    </EditorSheet>
  );
}
