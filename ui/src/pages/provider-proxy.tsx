import { type FormEvent, useEffect, useState } from "react";
import { useMutation } from "@tanstack/react-query";
import { CircleAlert, Loader2, Pencil, PlugZap, TriangleAlert } from "lucide-react";
import { api, body, HttpError, type Schemas } from "../api/client";
import { MASK, notAPassword, type Settings, useSaveSettings } from "../settings";
import { Alert, AlertDescription } from "@/components/ui/alert";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Failure, Field, Locked, SettingsPanel, Status, Toggle, useDiscardGuard } from "../ui";

type Proxy = Schemas["ProviderProxy"];

const PATH = "network.provider_proxy";

/** Where a saved password goes; a kept password only follows the same host and port. */
const destination = (p: Proxy) => `${p.host.trim().toLowerCase()}:${p.port}`;

/** The SOCKS5 proxy every provider connection takes, and the dialog that edits it. */
export function ProviderProxy({ settings, locked }: { settings: Settings; locked: (path: string) => boolean }) {
  const [editing, setEditing] = useState(false);
  const proxy = settings.network.provider_proxy;
  return (
    <SettingsPanel title="Provider proxy">
      <div className="flex flex-wrap items-center justify-between gap-3">
        <div className="min-w-0">
          <p className="font-medium">SOCKS5 proxy</p>
          <p className="text-muted-foreground mt-1 text-xs break-all">
            {proxy.enabled ? (
              <>
                Every provider connection goes through <span className="font-mono">{`${proxy.host}:${proxy.port}`}</span>
              </>
            ) : (
              "Off. Providers are reached directly."
            )}
          </p>
        </div>
        <Button variant="outline" size="sm" onClick={() => setEditing(true)}>
          <Pencil />
          Edit proxy
        </Button>
      </div>
      {/* Mounted while open, so each edit starts from the saved settings. */}
      {editing && <ProxyDialog settings={settings} locked={locked} onClose={() => setEditing(false)} />}
    </SettingsPanel>
  );
}

function ProxyDialog({
  settings,
  locked,
  onClose,
}: {
  settings: Settings;
  locked: (path: string) => boolean;
  onClose: () => void;
}) {
  const saved = settings.network.provider_proxy;
  const [draft, setDraft] = useState<Proxy>(saved);
  const save = useSaveSettings();
  const check = useMutation({
    mutationFn: (proxy: Proxy) => body(api.POST("/api/v1/providers/proxy-check", { body: { proxy } })),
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
  const fieldError = (field: keyof Proxy) =>
    same(save.variables?.network.provider_proxy) && save.error instanceof HttpError && save.error.path === `${PATH}.${field}`
      ? save.error.message
      : same(check.variables) && check.error instanceof HttpError && check.error.path === `${PATH}.${field}`
        ? check.error.message
        : undefined;
  // A kept password belongs to the saved address; a new address needs its password typed again.
  const moved = draft.password === MASK && destination(draft) !== destination(saved);
  const passwordError = fieldError("password") ?? (moved ? "The address changed: enter its password, or clear it." : undefined);
  // A result for other proxy settings is stale.
  const current = check.variables && JSON.stringify(check.variables) === JSON.stringify(draft) ? check : null;
  const failed = current?.data?.error ?? (current?.error && !(current.error instanceof HttpError && current.error.path) ? current.error.message : undefined);
  const plain = settings.providers.filter((p) => p.enabled && !p.tls);
  const target = settings.providers.find((p) => p.enabled);

  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (moved) return;
    const doc: Settings = { ...settings, network: { ...settings.network, provider_proxy: draft } };
    save.mutate(doc, { onSuccess: onClose });
  };

  return (
    <>
      <Dialog open onOpenChange={(next) => !next && guard.requestClose()}>
        <DialogContent className="sm:max-w-lg">
          <form className="space-y-4" onSubmit={submit}>
            <DialogHeader>
              <DialogTitle>Edit provider proxy</DialogTitle>
              <DialogDescription>
                Every Usenet provider connection goes through this SOCKS5 proxy, at every priority level, and the proxy looks up
                provider names. If it fails, providers wait for it; nothing connects directly. Arr and webhook traffic do not use it.
              </DialogDescription>
            </DialogHeader>
            <Toggle
              id="proxy-enabled"
              label={label("Use the proxy", "enabled")}
              hint="Off keeps the settings below for later."
              disabled={frozen("enabled")}
              checked={draft.enabled}
              onChange={(enabled) => set({ enabled })}
            />
            <div className="grid gap-4 sm:grid-cols-[1fr_7rem]">
              <Field id="proxy-host" label={label("Host", "host")} error={fieldError("host")}>
                <Input
                  id="proxy-host"
                  className="font-mono"
                  autoComplete="off"
                  spellCheck={false}
                  placeholder="socks.example.com"
                  required={draft.enabled}
                  disabled={frozen("host")}
                  value={draft.host}
                  onChange={(e) => set({ host: e.target.value })}
                />
              </Field>
              <Field id="proxy-port" label={label("Port", "port")} error={fieldError("port")}>
                <Input
                  id="proxy-port"
                  type="number"
                  className="font-mono"
                  min={1}
                  max={65535}
                  required
                  disabled={frozen("port")}
                  value={draft.port}
                  onChange={(e) => set({ port: Number(e.target.value) })}
                />
              </Field>
            </div>
            <div className="grid gap-4 sm:grid-cols-2">
              <Field id="proxy-username" label={label("Username (optional)", "username")} error={fieldError("username")}>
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
              <Field id="proxy-password" label={label("Password (optional)", "password")} error={passwordError}>
                <Input
                  id="proxy-password"
                  type="password"
                  {...notAPassword}
                  disabled={frozen("password")}
                  placeholder={draft.password === MASK ? "••••••••" : ""}
                  value={draft.password === MASK ? "" : draft.password}
                  onChange={(e) => set({ password: e.target.value || (saved.password ? MASK : "") })}
                />
                {draft.password === MASK && !fieldLocked("password") && (
                  <Button type="button" variant="link" size="xs" disabled={save.isPending} onClick={() => set({ password: "" })}>
                    Clear saved password
                  </Button>
                )}
              </Field>
            </div>
            <p className="text-muted-foreground text-xs">SOCKS5 sends the proxy username and password unencrypted.</p>
            {draft.enabled && plain.length > 0 && (
              <Alert>
                <TriangleAlert className="text-warning-text" />
                <AlertDescription>
                  {plain.length === 1 ? `${plain[0]?.name} has` : `${plain.length} providers have`} TLS off, so the proxy can
                  read their login and articles.
                </AlertDescription>
              </Alert>
            )}
            <div className="space-y-2">
              <div className="flex flex-wrap items-center gap-3">
                <Button
                  type="button"
                  variant="outline"
                  disabled={check.isPending || !draft.host.trim() || moved}
                  onClick={() => check.mutate(draft)}
                >
                  {check.isPending ? <Loader2 className="animate-spin" /> : <PlugZap />}
                  Test proxy
                </Button>
                {current &&
                  !current.isPending &&
                  (failed ? (
                    <p role="alert" className="text-destructive flex items-start gap-2">
                      <CircleAlert className="mt-0.5 size-4 shrink-0" />
                      {failed}
                    </p>
                  ) : (
                    current.isSuccess && <Status tone="success">Reached {target?.name ?? "the provider"}</Status>
                  ))}
              </div>
              <p className="text-muted-foreground text-xs">
                {target
                  ? `Opens a tunnel to ${target.name} and reads its greeting, without saving. Your provider login is not sent.`
                  : settings.providers.length > 0
                    ? "Enable a provider first: the test opens a tunnel to one."
                    : "Add a provider first: the test opens a tunnel to one."}
              </p>
            </div>
            {save.isError && !(save.error instanceof HttpError && save.error.path?.startsWith(PATH)) && <Failure error={save.error} />}
            <DialogFooter>
              <Button type="button" variant="outline" onClick={guard.requestClose}>
                Cancel
              </Button>
              <Button disabled={save.isPending || !dirty}>
                {save.isPending && <Loader2 className="animate-spin" />}
                Save proxy
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
      {guard.dialog}
    </>
  );
}
