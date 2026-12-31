import { type FormEvent, type RefObject, useEffect, useRef, useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Trans, useTranslation } from "react-i18next";
import { CircleAlert, Loader2, Pencil, PlugZap, TriangleAlert } from "lucide-react";
import { api, body, HttpError, type Schemas } from "../api/client";
import { MASK, notAPassword, type Settings, useSettings } from "../settings";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { Failure, Field, hasInvalidNumber, Locked, NumberInput, ReadFailure, SettingGroup, SettingsPanel, Status, Toggle, useDiscardGuard } from "../ui";

type Proxy = Schemas["ProviderProxy"];
type View = Schemas["SettingsView"];

const PATH = "network.provider_proxy";

/** Where a saved password goes; a kept password only follows the same host and port. */
const destination = (p: Proxy) => `${p.host.trim().toLowerCase()}:${p.port}`;

/** The SOCKS5 proxy every provider connection takes, and the dialog that edits it. */
export function ProviderProxy({ view, locked }: { view: View; locked: (path: string) => boolean }) {
  const { t } = useTranslation();
  const [editing, setEditing] = useState(false);
  const proxy = view.settings.network.provider_proxy;
  return (
    <SettingsPanel title={t("providers.proxy.panel")}>
      <SettingGroup id="provider-proxy" aria-describedby="provider-proxy-hint" className="flex flex-wrap items-center justify-between gap-3">
        <div className="min-w-0">
          <p id="provider-proxy-label" className="font-medium">
            {t("providers.proxy.name")}
            <Locked locked={locked(PATH)} />
          </p>
          <p id="provider-proxy-hint" className="text-muted-foreground mt-1 text-xs break-all">
            {proxy.enabled ? (
              <Trans
                i18nKey="providers.proxy.summary_on"
                values={{ address: `${proxy.host}:${proxy.port}` }}
                components={{ code: <span className="font-mono" /> }}
              />
            ) : (
              t("providers.proxy.summary_off")
            )}
          </p>
        </div>
        <Button variant="outline" size="sm" onClick={() => setEditing(true)}>
          <Pencil />
          {t("providers.proxy.edit")}
        </Button>
      </SettingGroup>
      {/* Mounted while open, so each edit starts from the saved settings. */}
      {editing && <ProxyDialog view={view} locked={locked} onClose={() => setEditing(false)} />}
    </SettingsPanel>
  );
}

/**
 * Saves only `network.provider_proxy` through the revision-checked PATCH, so a stale tab
 * never reverts settings someone else changed meanwhile. A conflict never saves on its own:
 * masked settings cannot show a rotated proxy password, so the user saves again.
 */
function useSaveProxy(base: { revision: RefObject<string>; proxy: Proxy }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (proxy: Proxy): Promise<View> => {
      try {
        return await body(
          api.PATCH("/api/v1/settings", {
            body: { revision: base.revision.current, changes: { network: { provider_proxy: proxy } } },
          }),
        );
      } catch (error) {
        if (!(error instanceof HttpError) || error.status !== 409) throw error;
        const fresh = await body(api.GET("/api/v1/settings"));
        client.setQueryData(["settings"], fresh);
        if (JSON.stringify(fresh.settings.network.provider_proxy) !== JSON.stringify(base.proxy))
          throw new HttpError(409, t("providers.proxy.conflict_changed"));
        // The visible proxy is unchanged: the next save goes on top of the new settings.
        // A kept password follows whatever password is saved by then.
        base.revision.current = fresh.revision;
        throw new HttpError(409, t("providers.proxy.conflict_settings"));
      }
    },
    onSuccess: (view) => client.setQueryData(["settings"], view),
  });
}

function ProxyDialog({
  view,
  locked,
  onClose,
}: {
  view: View;
  locked: (path: string) => boolean;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const settings: Settings = view.settings;
  // The page shows a failed refresh too, but the dialog covers it.
  const read = useSettings();
  // The revision and proxy the draft started from; a refetch while open does not move them.
  const revision = useRef(view.revision);
  const [base] = useState(() => ({ revision, proxy: view.settings.network.provider_proxy }));
  const saved = base.proxy;
  const [draft, setDraft] = useState<Proxy>(saved);
  const save = useSaveProxy(base);
  // Each test records the settings revision it ran against: a rotated saved password
  // changes the revision, not the masked draft.
  const check = useMutation({
    mutationFn: ({ proxy, providerId }: { proxy: Proxy; providerId?: string; revision: string }) =>
      body(api.POST("/api/v1/providers/proxy-check", { body: { proxy, provider_id: providerId } })),
  });

  // An edit makes an earlier save or test error stale.
  const set = (patch: Partial<Proxy>) => {
    setDraft((d) => ({ ...d, ...patch }));
    if (save.isError) save.reset();
    if (check.isError) check.reset();
  };
  const dirty = JSON.stringify(draft) !== JSON.stringify(saved);
  useEffect(() => {
    if (!dirty) return;
    const warn = (event: BeforeUnloadEvent) => event.preventDefault();
    window.addEventListener("beforeunload", warn);
    return () => window.removeEventListener("beforeunload", warn);
  }, [dirty]);
  const guard = useDiscardGuard(dirty, onClose);
  const fieldLocked = (field: keyof Proxy) => locked(`${PATH}.${field}`);
  // Frozen while saving: closing on success would drop an edit made meanwhile.
  const frozen = (field: keyof Proxy) => save.isPending || fieldLocked(field);
  const label = (text: string, field: keyof Proxy) => (
    <>
      {text}
      <Locked locked={fieldLocked(field)} />
    </>
  );
  // Only errors for the settings now in the form; an edit while pending makes them stale.
  const same = (proxy: Proxy | undefined) => !!proxy && JSON.stringify(proxy) === JSON.stringify(draft);
  const serverError = (field: keyof Proxy) =>
    same(save.variables) && save.error instanceof HttpError && save.error.path === `${PATH}.${field}`
      ? save.error.message
      : same(check.variables?.proxy) && check.error instanceof HttpError && check.error.path === `${PATH}.${field}`
        ? check.error.message
        : undefined;
  // A save or test error appears after an action, so it is announced; it stays on its field.
  const fieldError = (field: keyof Proxy) => {
    const message = serverError(field);
    return message ? (
      <span role="alert" lang="en">
        {message}
      </span>
    ) : undefined;
  };
  // A kept password belongs to the saved address; a new address needs its password typed again.
  const moved = draft.password === MASK && destination(draft) !== destination(saved);
  const passwordError = fieldError("password") ?? (moved ? t("providers.proxy.moved") : undefined);
  // A result for other proxy settings is stale.
  const current = check.variables?.revision === view.revision && same(check.variables?.proxy) ? check : null;
  const failed = current?.data?.error ?? (current?.error && !(current.error instanceof HttpError && current.error.path) ? current.error.message : undefined);
  const plain = settings.providers.filter((p) => p.enabled && !p.tls);
  // Why Test proxy is off, when it is not obvious; a pending test shows its spinner.
  const blockedBy = !draft.host.trim()
    ? t("providers.proxy.test_needs_host")
    : moved
      ? t("providers.proxy.test_needs_password")
      : undefined;
  const target = settings.providers.find((p) => p.enabled);

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (moved) return;
    save.mutate(draft, { onSuccess: onClose });
  };

  return (
    <>
      <Dialog open onOpenChange={(next) => !next && guard.requestClose()}>
        <DialogContent className="sm:max-w-lg">
          <form className="space-y-4" onSubmit={submit}>
            <DialogHeader>
              <DialogTitle>{t("providers.proxy.title")}</DialogTitle>
              <DialogDescription>{t("providers.proxy.description")}</DialogDescription>
            </DialogHeader>
            <Toggle
              id="proxy-enabled"
              label={label(t("providers.proxy.enabled"), "enabled")}
              hint={t("providers.proxy.enabled_hint")}
              disabled={frozen("enabled")}
              checked={draft.enabled}
              onChange={(enabled) => set({ enabled })}
            />
            <div className="grid gap-4 sm:grid-cols-[1fr_7rem]">
              <Field id="proxy-host" label={label(t("providers.proxy.host"), "host")} error={fieldError("host")}>
                <Input
                  id="proxy-host"
                  className="font-mono"
                  autoComplete="off"
                  spellCheck={false}
                  // An example host name. i18next-instrument-ignore-next-line
                  placeholder="socks.example.com"
                  required={draft.enabled}
                  disabled={frozen("host")}
                  value={draft.host}
                  onChange={(e) => set({ host: e.target.value })}
                />
              </Field>
              <Field id="proxy-port" label={label(t("providers.proxy.port"), "port")} error={fieldError("port")}>
                <NumberInput
                  id="proxy-port"
                  className="font-mono"
                  min={1}
                  max={65535}
                  disabled={frozen("port")}
                  value={draft.port}
                  onChange={(port) => set({ port })}
                />
              </Field>
            </div>
            <div className="grid gap-4 sm:grid-cols-2">
              <Field id="proxy-username" label={label(t("providers.proxy.username"), "username")} error={fieldError("username")}>
                <Input
                  id="proxy-username"
                  autoComplete="off"
                  autoCapitalize="off"
                  spellCheck={false}
                  disabled={frozen("username")}
                  value={draft.username}
                  onChange={(e) => set({ username: e.target.value })}
                />
              </Field>
              <Field id="proxy-password" label={label(t("providers.proxy.password"), "password")} error={passwordError}>
                <Input
                  id="proxy-password"
                  type="password"
                  {...notAPassword}
                  disabled={frozen("password")}
                  // The mask of a saved password. i18next-instrument-ignore-next-line
                  placeholder={draft.password === MASK ? "••••••••" : ""}
                  value={draft.password === MASK ? "" : draft.password}
                  onChange={(e) => set({ password: e.target.value || (saved.password ? MASK : "") })}
                />
                {draft.password === MASK && !fieldLocked("password") && (
                  <Button
                    type="button"
                    variant="link"
                    size="xs"
                    disabled={save.isPending}
                    onClick={() => {
                      set({ password: "" });
                      // This button goes away with the stored password.
                      document.getElementById("proxy-password")?.focus();
                    }}
                  >
                    {t("providers.proxy.clear_password")}
                  </Button>
                )}
              </Field>
            </div>
            <p className="text-muted-foreground text-xs">{t("providers.proxy.unencrypted")}</p>
            {draft.enabled && plain.length > 0 && (
              <Alert>
                <TriangleAlert className="text-warning-text" />
                <AlertDescription>
                  {plain.length === 1
                    ? t("providers.proxy.plain_named", { name: plain[0]?.name })
                    : t("providers.proxy.plain", { count: plain.length })}
                </AlertDescription>
              </Alert>
            )}
            <div className="space-y-2">
              <div className="flex flex-wrap items-center gap-3">
                <Button
                  type="button"
                  variant="outline"
                  disabled={check.isPending || !draft.host.trim() || moved}
                  aria-describedby={blockedBy ? "proxy-test-blocked" : undefined}
                  onClick={(e) => {
                    if (hasInvalidNumber(e.currentTarget.form)) return;
                    check.mutate({ proxy: draft, providerId: target?.id, revision: view.revision });
                  }}
                >
                  {check.isPending ? <Loader2 className="animate-spin" /> : <PlugZap />}
                  {t("providers.proxy.test")}
                </Button>
                {/* Always mounted, so screen readers announce a result that appears in it. */}
                <span role="status" className="min-w-0">
                  {current && !current.isPending && !failed && current.isSuccess && (
                    <Status tone="success" className="min-w-0 whitespace-normal">
                      <span className="min-w-0 break-words">
                        {target ? t("providers.proxy.reached", { name: target.name }) : t("providers.proxy.reached_any")}
                      </span>
                    </Status>
                  )}
                </span>
                {current && !current.isPending && failed && (
                  <p role="alert" className="text-destructive flex min-w-0 items-start gap-2">
                    <CircleAlert className="mt-0.5 size-4 shrink-0" />
                    <span lang="en" className="min-w-0 break-words">
                      {failed}
                    </span>
                  </p>
                )}
              </div>
              {blockedBy && (
                <p id="proxy-test-blocked" className="text-muted-foreground text-xs">
                  {blockedBy}
                </p>
              )}
              <p className="text-muted-foreground text-xs">
                {target
                  ? t("providers.proxy.test_hint", { name: target.name })
                  : settings.providers.length > 0
                    ? t("providers.proxy.test_enable_first")
                    : t("providers.proxy.test_add_first")}
              </p>
            </div>
            <ReadFailure query={read} modal />
            {save.isError && !(save.error instanceof HttpError && save.error.path?.startsWith(PATH)) && <Failure error={save.error} />}
            <DialogFooter>
              <Button type="button" variant="outline" onClick={guard.requestClose}>
                {t("common.cancel")}
              </Button>
              {/* Blocked by a kept password, it stays focusable so its tooltip can say why. */}
              <Tooltip>
                <TooltipTrigger asChild>
                  <Button disabled={save.isPending || !dirty} aria-disabled={moved || undefined} className="aria-disabled:opacity-50">
                    {save.isPending && <Loader2 className="animate-spin" />}
                    {t("providers.proxy.save")}
                  </Button>
                </TooltipTrigger>
                {moved && <TooltipContent>{t("providers.proxy.moved_save")}</TooltipContent>}
              </Tooltip>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
      {guard.dialog}
    </>
  );
}
