import { type ReactNode, useEffect, useMemo, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Trans, useTranslation } from "react-i18next";
import { CircleAlert, Info, Loader2, Pencil, PlugZap, Plus, Trash2, TriangleAlert } from "lucide-react";
import { cn } from "@/lib/utils";
import { api, body, HttpError } from "../api/client";
import type { paths } from "../api/schema";
import { ago, stamp } from "../format";
import type { MessageKey } from "../i18n";
import {
  allowsPrivate,
  blankDestination,
  currentReport,
  type Destination,
  entered,
  events,
  fields,
  fieldsOf,
  forSubmission,
  incomplete,
  type Kind,
  keepsStored,
  kinds,
  needsReentry,
  type NotificationEvent,
  optional,
  setText,
  text,
  type TextField,
  withKind,
  withUrl,
} from "../notifications";
import { useUsesTorrents } from "../debrid-accounts";
import { MASK, notAPassword, StaleSettings, usePatchSettings, useSettings, uuid } from "../settings";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import {
  ConfirmButton,
  EditorSheet,
  Empty,
  Failure,
  Field,
  FieldGroup,
  IconButton,
  Loading,
  SettingsSection,
  Status,
  type Tone,
  Toggle,
} from "../ui";

type Deliveries = paths["/api/v1/notifications"]["get"]["responses"][200]["content"]["application/json"];
type Delivery = Deliveries["destinations"][number];

/** The placeholder of a stored value. Dots read the same in every language. */
const MASK_DOTS = "••••••••";

const serviceNames: Record<Kind, MessageKey> = {
  discord: "notifications.service.discord.name",
  slack: "notifications.service.slack.name",
  telegram: "notifications.service.telegram.name",
  gotify: "notifications.service.gotify.name",
  ntfy: "notifications.service.ntfy.name",
  pushover: "notifications.service.pushover.name",
  webhook: "notifications.service.webhook.name",
};

/** What each service is and where its messages go, under the service picker. */
const serviceHelp: Record<Kind, MessageKey> = {
  discord: "notifications.service.discord.help",
  slack: "notifications.service.slack.help",
  telegram: "notifications.service.telegram.help",
  gotify: "notifications.service.gotify.help",
  ntfy: "notifications.service.ntfy.help",
  pushover: "notifications.service.pushover.help",
  webhook: "notifications.service.webhook.help",
};

/** One text field of one service: `gotify.token`. */
type FieldId = { [K in Kind]: `${K}.${(typeof fields)[K][number]}` }[Kind];

const fieldLabels: Record<FieldId, MessageKey> = {
  "discord.url": "notifications.field.discord_url.label",
  "slack.url": "notifications.field.slack_url.label",
  "telegram.token": "notifications.field.telegram_token.label",
  "telegram.chat_id": "notifications.field.telegram_chat_id.label",
  "gotify.url": "notifications.field.gotify_url.label",
  "gotify.token": "notifications.field.gotify_token.label",
  "ntfy.url": "notifications.field.ntfy_url.label",
  "ntfy.topic": "notifications.field.ntfy_topic.label",
  "ntfy.token": "notifications.field.ntfy_token.label",
  "pushover.token": "notifications.field.pushover_token.label",
  "pushover.user_key": "notifications.field.pushover_user_key.label",
  "webhook.url": "notifications.field.webhook_url.label",
  "webhook.secret": "notifications.field.webhook_secret.label",
};

/** Where to find each value. */
const fieldHints: Record<FieldId, MessageKey> = {
  "discord.url": "notifications.field.discord_url.hint",
  "slack.url": "notifications.field.slack_url.hint",
  "telegram.token": "notifications.field.telegram_token.hint",
  "telegram.chat_id": "notifications.field.telegram_chat_id.hint",
  "gotify.url": "notifications.field.gotify_url.hint",
  "gotify.token": "notifications.field.gotify_token.hint",
  "ntfy.url": "notifications.field.ntfy_url.hint",
  "ntfy.topic": "notifications.field.ntfy_topic.hint",
  "ntfy.token": "notifications.field.ntfy_token.hint",
  "pushover.token": "notifications.field.pushover_token.hint",
  "pushover.user_key": "notifications.field.pushover_user_key.hint",
  "webhook.url": "notifications.field.webhook_url.hint",
  "webhook.secret": "notifications.field.webhook_secret.hint",
};

/** Example values: addresses and IDs are the same in every language. */
const fieldPlaceholders: Partial<Record<FieldId, string>> = {
  "discord.url": "https://discord.com/api/webhooks/…",
  "slack.url": "https://hooks.slack.com/services/…",
  "telegram.chat_id": "-1001234567890",
  "gotify.url": "https://gotify.example.com",
  "ntfy.url": "https://ntfy.sh",
  "webhook.url": "https://example.com/notify",
};

/** Fields typed as passwords; addresses, topics and chat IDs stay readable while typed. */
const hiddenFields = new Set<TextField>(["token", "user_key", "secret"]);

/** The button that removes a stored optional value. */
const clearLabels: Partial<Record<TextField, MessageKey>> = {
  token: "notifications.sheet.clear_token",
  secret: "notifications.sheet.clear_secret",
};

const eventLabels: Record<NotificationEvent, MessageKey> = {
  "queue.import.failed": "notifications.event.queue_import_failed.label",
  "queue.import.completed": "notifications.event.queue_import_completed.label",
  "health.action_needed": "notifications.event.health_action_needed.label",
  "health.recovered": "notifications.event.health_recovered.label",
  "provider.unavailable": "notifications.event.provider_unavailable.label",
  "provider.recovered": "notifications.event.provider_recovered.label",
};

const eventHints: Record<NotificationEvent, MessageKey> = {
  "queue.import.failed": "notifications.event.queue_import_failed.details",
  "queue.import.completed": "notifications.event.queue_import_completed.details",
  "health.action_needed": "notifications.event.health_action_needed.details",
  "health.recovered": "notifications.event.health_recovered.details",
  "provider.unavailable": "notifications.event.provider_unavailable.details",
  "provider.recovered": "notifications.event.provider_recovered.details",
};

/** What the same event covers where torrents are used. */
const torrentHints: Record<NotificationEvent, MessageKey> = {
  "queue.import.failed": "notifications.event_torrents.queue_import_failed",
  "queue.import.completed": "notifications.event_torrents.queue_import_completed",
  "health.action_needed": "notifications.event_torrents.health_action_needed",
  "health.recovered": "notifications.event_torrents.health_recovered",
  "provider.unavailable": "notifications.event_torrents.provider_unavailable",
  "provider.recovered": "notifications.event_torrents.provider_recovered",
};

/**
 * The outcome of the last delivery, from the in-memory status since the last restart.
 * t("notifications.delivery.failed") t("notifications.delivery.accepted") t("notifications.delivery.sending")
 */
function lastDelivery(d?: Delivery): { tone: Tone; label: MessageKey; at?: number } | null {
  if (d?.sending) return { tone: "muted", label: "notifications.delivery.sending", at: d.last_attempt_ms ?? undefined };
  if (d?.error) return { tone: "destructive", label: "notifications.delivery.failed", at: d.last_attempt_ms ?? undefined };
  if (d?.last_success_ms != null) return { tone: "success", label: "notifications.delivery.accepted", at: d.last_success_ms };
  return null;
}

/**
 * The notification destinations; each change saves at once, like Arr instances.
 * `onDirtyChange` hears only whether the open sheet has unsaved edits, never the draft, so no secret leaves the sheet.
 */
export function Notifications({
  title,
  description,
  onDirtyChange,
}: {
  title: string;
  description: string;
  onDirtyChange: (dirty: boolean) => void;
}) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const settings = useSettings();
  const save = usePatchSettings();
  const [editing, setEditing] = useState<{ initial: Destination; saved?: Destination; revision: string } | null>(null);
  // Kept in memory by the server since its last restart; nothing pushes changes, so the page polls.
  const deliveries = useQuery({
    // A receiver can change without changing its ID. Never show a result
    // cached for the previous settings revision beside the new receiver.
    queryKey: ["notifications", settings.data?.revision],
    enabled: !!settings.data,
    queryFn: () => body(api.GET("/api/v1/notifications")),
    refetchInterval: 5000,
  });

  const report = currentReport(deliveries.data, settings.data?.revision);
  const mismatch = !!deliveries.data && !report;
  // Another session can replace a receiver. Retry a failed refresh on the next
  // successful status poll, even when the report itself has not changed.
  useEffect(() => {
    if (mismatch) void client.invalidateQueries({ queryKey: ["settings"] }, { cancelRefetch: false });
  }, [client, mismatch, deliveries.dataUpdatedAt]);

  if (!settings.data)
    return (
      <SettingsSection title={title} description={description}>
        {settings.isError ? <Failure error={settings.error} /> : <Loading />}
      </SettingsSection>
    );

  const view = settings.data;
  const locked = view.locked.some((l) => l === "notification_destinations" || l.startsWith("notification_destinations."));
  const list = view.settings.notification_destinations;
  const saved = editing?.saved;
  const stale = editing !== null && editing.revision !== view.revision;
  const statusOf = (id: string | undefined) => report?.destinations.find((s) => s.id === id);
  const dropped = report?.dropped ?? 0;
  // Only the list, on the revision it was read at: a stale page must not revert another setting saved elsewhere.
  const store = (next: Destination[], after?: () => void) =>
    save.mutate({ revision: view.revision, changes: { notification_destinations: next } }, { onSuccess: after });
  const add = () => {
    save.reset();
    setEditing({ initial: blankDestination(uuid()), revision: view.revision });
  };
  const addButton = (variant: "default" | "outline") => (
    <Button variant={variant} disabled={locked || save.isPending} onClick={add}>
      <Plus />
      {t("notifications.add")}
    </Button>
  );

  return (
    <SettingsSection title={title} description={description} actions={addButton("default")}>
      {locked && (
        <Alert>
          <Info />
          <AlertDescription>{t("notifications.locked")}</AlertDescription>
        </Alert>
      )}
      {save.isError && editing === null && <Failure error={save.error} />}
      {deliveries.isError && (
        <p role="alert" className="text-destructive flex items-start gap-2 text-xs break-words">
          <CircleAlert className="mt-px size-3.5 shrink-0" />
          <span>
            <Trans
              i18nKey="notifications.delivery.status_failed"
              values={{ error: deliveries.error.message }}
              components={{ server: <span lang="en" /> }}
            />
          </span>
        </p>
      )}
      {dropped > 0 && (
        <Alert>
          <TriangleAlert className="text-warning-text" />
          <AlertDescription>{t("notifications.dropped", { count: dropped })}</AlertDescription>
        </Alert>
      )}
      {list.length === 0 ? (
        <Empty title={t("notifications.empty.title")} action={!locked && addButton("outline")}>
          {t("notifications.empty.description")}
        </Empty>
      ) : (
        <ul className="bg-card divide-y rounded-lg border">
          {list.map((d) => (
            <li key={d.id} className="flex items-start gap-3 px-3 py-2.5">
              <div className={cn("min-w-0 flex-1", !d.enabled && "opacity-60")}>
                <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                  <span className="min-w-0 truncate font-medium" title={d.name}>
                    {d.name}
                  </span>
                  <Badge variant="secondary">{t(serviceNames[d.service.kind])}</Badge>
                  {!d.enabled && <Badge variant="outline">{t("common.disabled")}</Badge>}
                </div>
                <div className="text-muted-foreground text-xs">
                  {d.events.length === 0 ? t("notifications.events_none") : t("notifications.events", { count: d.events.length })}
                </div>
                {d.enabled && !mismatch && <Summary delivery={statusOf(d.id)} />}
              </div>
              <div className="flex shrink-0 items-center gap-2">
                <Switch
                  aria-label={t("notifications.enable", { name: d.name })}
                  checked={d.enabled}
                  disabled={locked || save.isPending}
                  onCheckedChange={(enabled) => {
                    save.reset();
                    store(list.map((x) => (x.id === d.id ? { ...x, enabled } : x)));
                  }}
                />
                <div className="flex gap-2 max-sm:[&_button]:size-9">
                  <IconButton
                    disabled={save.isPending}
                    label={locked ? t("notifications.view", { name: d.name }) : t("notifications.edit", { name: d.name })}
                    onClick={() => {
                      save.reset();
                      setEditing({ initial: d, saved: d, revision: view.revision });
                    }}
                  >
                    <Pencil />
                  </IconButton>
                  {!locked && (
                    <ConfirmButton
                      icon={<Trash2 />}
                      disabled={save.isPending}
                      label={t("notifications.remove.label", { name: d.name })}
                      title={t("notifications.remove.title", { name: d.name })}
                      message={t("notifications.remove.pending")}
                      confirm={t("common.remove")}
                      onConfirm={() => store(list.filter((x) => x.id !== d.id))}
                    />
                  )}
                </div>
              </div>
            </li>
          ))}
        </ul>
      )}
      <DestinationSheet
        destination={editing?.initial ?? null}
        saved={saved}
        locked={locked}
        stale={stale}
        revision={view.revision}
        delivery={stale ? undefined : statusOf(saved?.id)}
        error={editing ? save.error : null}
        errorPath={`notification_destinations[${saved ? list.findIndex((x) => x.id === saved.id) : list.length}]`}
        submitted={save.variables?.changes.notification_destinations?.find((d) => d.id === editing?.initial.id)}
        saving={save.isPending}
        onDirtyChange={onDirtyChange}
        onSave={(d) => {
          const next = saved ? list.map((x) => (x.id === d.id ? d : x)) : [...list, d];
          store(next, () => setEditing((current) => (current === editing ? null : current)));
        }}
        onClose={() => {
          // A settled save belongs to the closed sheet; a pending one still reports on the list.
          if (!save.isPending) save.reset();
          setEditing(null);
        }}
      />
    </SettingsSection>
  );
}

function Paused({ reason }: { reason: string }) {
  const { t } = useTranslation();
  return (
    <>
      <Status tone="warning">{t("notifications.delivery.paused")}</Status>
      <span lang="en" className="text-muted-foreground min-w-0 break-words">{reason}</span>
    </>
  );
}

/** A pause takes priority in the list. The sheet also shows the last delivery. */
function Summary({ delivery }: { delivery?: Delivery }) {
  const { t } = useTranslation();
  const last = lastDelivery(delivery);
  return (
    <div className="flex min-w-0 flex-wrap items-center gap-x-2 text-xs">
      {delivery?.paused_reason ? (
        <Paused reason={delivery.paused_reason} />
      ) : last ? (
        <>
          <Status tone={last.tone}>{t(last.label)}</Status>
          {last.at != null && (
            <span className="text-muted-foreground" title={stamp(last.at)}>
              {ago(last.at)}
            </span>
          )}
          {!delivery?.sending && delivery?.error && (
            <span lang="en" className="text-muted-foreground min-w-0 truncate" title={delivery.error}>
              {delivery.error}
            </span>
          )}
          {delivery?.retry_at_ms != null && <Retry at={delivery.retry_at_ms} />}
        </>
      ) : (
        <Status tone="muted">{t("notifications.delivery.no_result")}</Status>
      )}
      {!!delivery?.dropped && <span className="text-warning-text">{t("notifications.delivery.dropped", { count: delivery.dropped })}</span>}
    </div>
  );
}

function Retry({ at }: { at: number }) {
  const { t } = useTranslation();
  return (
    <span className="text-muted-foreground" title={stamp(at)}>
      {at > Date.now() ? t("notifications.delivery.retry", { when: ago(at) }) : t("notifications.delivery.retry_now")}
    </span>
  );
}

/** Add, edit or (when locked) view one destination. */
function DestinationSheet({
  destination,
  saved,
  locked,
  stale,
  revision,
  delivery,
  error,
  errorPath,
  submitted,
  saving,
  onDirtyChange,
  onSave,
  onClose,
}: {
  destination: Destination | null;
  /** The saved destination with the same id; absent for a new one. */
  saved?: Destination;
  locked: boolean;
  stale: boolean;
  revision: string;
  delivery?: Delivery;
  error: Error | null;
  /** The settings path of this destination, `notification_destinations[2]`, as the server writes it; a save error under it goes to its field. */
  errorPath: string;
  submitted?: Destination;
  saving: boolean;
  onDirtyChange: (dirty: boolean) => void;
  onSave: (destination: Destination) => void;
  onClose: () => void;
}) {
  const { t } = useTranslation();
  const torrents = useUsesTorrents();
  const [draft, setDraft] = useState<Destination | null>(destination);
  useEffect(() => setDraft(destination), [destination]);
  // Test and Save match responses to the submitted object while the draft is unchanged.
  const payload = useMemo(() => draft && forSubmission(draft), [draft]);
  // Until the effect above loads the draft of a newly opened destination, the draft is null or the last one's.
  const dirty = !!draft && draft.id === destination?.id && JSON.stringify(draft) !== JSON.stringify(destination);
  // Settings' page guard covers browser Back, reload and tab close; closing, saving or unmounting clears it.
  useEffect(() => {
    if (!dirty) return;
    onDirtyChange(true);
    return () => onDirtyChange(false);
  }, [dirty, onDirtyChange]);
  const set = (patch: Partial<Destination>) => setDraft((d) => (d ? { ...d, ...patch } : d));
  const isNew = destination !== null && !saved;
  const kind = draft?.service.kind;
  // Only the error of the values now in the form; an edit makes it stale. The stale notice already says what a
  // conflict does, but not that a save failed for another reason, even one the server stored.
  const shown = payload === submitted && !(stale && error instanceof StaleSettings) ? error : null;
  // A save error about one field, `notification_destinations[2].service.url`, goes under that field.
  const fieldPaths = kind ? ["name", "service.topic_id", ...fieldsOf(kind).map((f) => `service.${f}`)] : [];
  const about =
    shown instanceof HttpError && shown.path?.startsWith(`${errorPath}.`) ? shown.path.slice(errorPath.length + 1) : undefined;
  // The list may have moved under a stale sheet, and its fields are disabled: show the error beside the actions.
  const onField = !stale && about !== undefined && fieldPaths.includes(about);
  /** The save error, when it is about `path`. The server writes it, so it is marked as English and announced. */
  const fieldError = (path: string) =>
    onField && about === path ? (
      <span role="alert" lang="en">
        {shown?.message}
      </span>
    ) : undefined;
  // Nothing shows near Save for a field error, so focus moves to the field, which scrolls it into view.
  const invalid =
    !onField || about === undefined
      ? undefined
      : about === "name"
        ? "notify-name"
        : about === "service.topic_id"
          ? "notify-topic-id"
          : `notify-${about.slice("service.".length)}`;
  useEffect(() => {
    if (invalid) document.getElementById(invalid)?.focus();
  }, [shown, invalid]);

  return (
    <EditorSheet
      open={destination !== null}
      title={
        isNew
          ? t("notifications.sheet.title_add")
          : locked
            ? (destination?.name ?? "")
            : t("notifications.sheet.title_edit", { name: destination?.name })
      }
      description={locked ? t("notifications.sheet.description_locked") : t("notifications.sheet.description")}
      dirty={dirty}
      saving={saving}
      error={onField || stale ? null : shown}
      notice={
        stale && (
          <div className="space-y-3">
            {shown && <Failure error={shown} />}
            <p role="alert" className="text-destructive text-sm">{t("notifications.sheet.stale")}</p>
          </div>
        )
      }
      submit={isNew ? t("notifications.sheet.submit_add") : t("common.save_changes")}
      readOnly={locked || stale}
      onSubmit={() => payload && !locked && !stale && !saving && onSave(payload)}
      onClose={onClose}
    >
      {draft && kind && (
        <>
          {/* The reason to open a paused destination, so it comes first. */}
          {delivery?.paused_reason && (
            <Alert>
              <TriangleAlert className="text-warning-text" />
              <AlertTitle>{t("notifications.delivery.saved_paused")}</AlertTitle>
              <AlertDescription lang="en" className="break-words">
                {delivery.paused_reason}
              </AlertDescription>
            </Alert>
          )}
          <fieldset disabled={locked || saving || stale} className="space-y-4">
            <Field id="notify-service" label={t("notifications.sheet.service")} hint={t(serviceHelp[kind])} layout="horizontal">
              <Select value={kind} onValueChange={(k) => setDraft((d) => d && withKind(d, saved, k as Kind))}>
                <SelectTrigger id="notify-service" className="w-full">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  {kinds.map((k) => (
                    <SelectItem key={k} value={k}>
                      {t(serviceNames[k])}
                    </SelectItem>
                  ))}
                </SelectContent>
              </Select>
            </Field>
            <Field id="notify-name" label={t("notifications.sheet.name")} layout="horizontal" error={fieldError("name")}>
              <Input id="notify-name" required value={draft.name} onChange={(e) => set({ name: e.target.value })} />
            </Field>
            {fieldsOf(kind).map((field) => (
              <ServiceField
                key={`${kind}.${field}`}
                draft={draft}
                saved={saved}
                field={field}
                error={fieldError(`service.${field}`)}
                onChange={(value) => setDraft((d) => d && (field === "url" ? withUrl(d, saved, value) : { ...d, service: setText(d.service, field, value) }))}
              />
            ))}
            {draft.service.kind === "telegram" && (
              <Field
                id="notify-topic-id"
                label={t("notifications.field.telegram_topic_id.label")}
                hint={t("notifications.field.telegram_topic_id.hint")}
                error={fieldError("service.topic_id")}
                layout="horizontal"
              >
                <Input
                  id="notify-topic-id"
                  type="number"
                  min={2}
                  max={2147483647}
                  step={1}
                  inputMode="numeric"
                  className="font-mono"
                  value={draft.service.topic_id ?? ""}
                  onChange={(e) => {
                    const topic_id = Number.isFinite(e.target.valueAsNumber) ? e.target.valueAsNumber : null;
                    setDraft((d) => (d && d.service.kind === "telegram" ? { ...d, service: { ...d.service, topic_id } } : d));
                  }}
                />
              </Field>
            )}
            {allowsPrivate(kind) && (
              <Toggle
                id="notify-private"
                label={t("notifications.sheet.private.label")}
                hint={t("notifications.sheet.private.hint")}
                disabled={locked}
                checked={draft.allow_private}
                onChange={(allow_private) => set({ allow_private })}
              />
            )}
            <Toggle id="notify-enabled" label={t("common.enabled")} disabled={locked} checked={draft.enabled} onChange={(enabled) => set({ enabled })} />
          </fieldset>
          <FieldGroup title={t("notifications.sheet.events")}>
            <ul className="space-y-3">
              {events.map((e) => {
                const id = `notify-event-${e.replaceAll(".", "-")}`;
                return (
                  <li key={e} className="flex items-start gap-3">
                    <Checkbox
                      id={id}
                      className="mt-0.5"
                      aria-describedby={`${id}-hint`}
                      disabled={locked || saving || stale}
                      checked={draft.events.includes(e)}
                      onCheckedChange={(on) =>
                        setDraft(
                          (d) =>
                            d && {
                              ...d,
                              // Kept in the listed order, so ticking and unticking leaves no change behind.
                              events: events.filter((x) => (x === e ? on === true : d.events.includes(x))),
                            },
                        )
                      }
                    />
                    <div className="space-y-0.5">
                      <Label htmlFor={id}>{t(eventLabels[e])}</Label>
                      <p id={`${id}-hint`} className="text-muted-foreground text-xs">
                        {t(eventHints[e])}
                        {torrents && ` ${t(torrentHints[e])}`}
                      </p>
                    </div>
                  </li>
                );
              })}
            </ul>
            {draft.events.length === 0 && <p className="text-muted-foreground text-xs">{t("notifications.sheet.events_none")}</p>}
          </FieldGroup>
          {!stale && payload && <DestinationTest key={revision} destination={payload} revision={revision} />}
          {saved && !stale && (
            <FieldGroup title={t("notifications.sheet.delivery")}>
              <DeliveryDetails delivery={delivery} />
            </FieldGroup>
          )}
        </>
      )}
    </EditorSheet>
  );
}

/** One text field of a service. A stored value shows as dots, and typing replaces it. */
function ServiceField({
  draft,
  saved,
  field,
  error,
  onChange,
}: {
  draft: Destination;
  saved?: Destination;
  field: TextField;
  /** A save error about this field. */
  error?: ReactNode;
  onChange: (value: string) => void;
}) {
  const { t } = useTranslation();
  const kind = draft.service.kind;
  const fieldId = `${kind}.${field}` as FieldId;
  const id = `notify-${field}`;
  const value = text(draft.service, field);
  const keeps = keepsStored(draft, saved, field);
  const isOptional = optional(kind, field);
  const clearLabel = clearLabels[field];
  const removed = isOptional && keeps && value === "";
  const hint = needsReentry(draft, saved, field)
    ? t("notifications.sheet.reenter")
    : removed
      ? t("notifications.sheet.removed")
      : t(fieldHints[fieldId]);
  return (
    <Field id={id} label={t(fieldLabels[fieldId])} hint={hint} error={error} layout="horizontal">
      <div className="flex flex-wrap gap-2">
        <Input
          id={id}
          // A URL field checks its form before Save, like a test does.
          type={hiddenFields.has(field) ? "password" : field === "url" ? "url" : "text"}
          className="min-w-48 flex-1 font-mono"
          {...notAPassword}
          placeholder={value === MASK ? MASK_DOTS : fieldPlaceholders[fieldId]}
          required={!isOptional && value !== MASK}
          value={value === MASK ? "" : value}
          // An emptied required field keeps its stored value; an emptied optional one is removed.
          onChange={(e) => onChange(entered(field, e.target.value) || (keeps && !isOptional ? MASK : ""))}
        />
        {isOptional && value === MASK && clearLabel && (
          <Button
            type="button"
            variant="outline"
            onClick={() => {
              onChange("");
              // This button goes away with the stored value.
              document.getElementById(id)?.focus();
            }}
          >
            {t(clearLabel)}
          </Button>
        )}
      </div>
    </Field>
  );
}

// A test result belongs only to the draft that was sent. Never put credentials in a React key.
function DestinationTest({ destination, revision }: { destination: Destination; revision: string }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const test = useMutation({
    gcTime: 0,
    mutationFn: (draft: Destination) => body(api.POST("/api/v1/notifications/test", { body: { revision, destination: draft } })),
    // The settings changed since the sheet opened. Reloading them marks the sheet stale; the test is not resent.
    onError: (error) => {
      if (error instanceof HttpError && error.status === 409) void client.invalidateQueries({ queryKey: ["settings"] });
    },
  });
  const current = test.variables === destination;
  const result = current ? test.data : undefined;
  const reason = test.error?.message ?? result?.error;
  const blocked = incomplete(destination.service);
  return (
    <div className="space-y-2">
      <div className="flex flex-wrap items-center gap-3">
        <Button
          type="button"
          variant="outline"
          disabled={test.isPending || blocked !== null}
          aria-describedby={blocked ? "notify-test-blocked" : undefined}
          onClick={() => test.mutate(destination)}
        >
          {test.isPending ? <Loader2 className="animate-spin" /> : <PlugZap />}
          {t("notifications.test.send")}
        </Button>
        {/* Always mounted, so screen readers announce a result that appears in it. */}
        <span role="status">{result?.ok && <Status tone="success">{t("notifications.test.sent")}</Status>}</span>
      </div>
      {blocked && (
        <p id="notify-test-blocked" className="text-muted-foreground text-xs">
          {blocked === "url" ? t("notifications.test.needs_url") : t("notifications.test.needs_fields")}
        </p>
      )}
      {current && (test.isError || (result && !result.ok)) && (
        <p role="alert" className="text-destructive flex items-start gap-2 break-words">
          <CircleAlert className="mt-0.5 size-4 shrink-0" />
          {reason ? <span lang="en">{reason}</span> : t("notifications.test.rejected")}
        </p>
      )}
      <p className="text-muted-foreground text-xs">{t("notifications.test.hint")}</p>
    </div>
  );
}

/** The last delivery of a saved destination, as the server has kept it since its last restart. */
function DeliveryDetails({ delivery }: { delivery?: Delivery }) {
  const { t } = useTranslation();
  const last = lastDelivery(delivery);
  return (
    <div className="space-y-2">
      {last ? (
        <p className="flex flex-wrap items-center gap-x-2">
          <Status tone={last.tone}>{t(last.label)}</Status>
          {last.at != null && (
            <span className="text-muted-foreground" title={stamp(last.at)}>
              · {ago(last.at)}
            </span>
          )}
        </p>
      ) : (
        <p className="text-muted-foreground">{t("notifications.delivery.no_result")}</p>
      )}
      {!delivery?.sending && delivery?.error && delivery.error !== delivery.paused_reason && (
        <p lang="en" className="text-destructive flex items-start gap-2 break-words">
          <CircleAlert className="mt-0.5 size-4 shrink-0" />
          {delivery.error}
        </p>
      )}
      {!delivery?.paused_reason && delivery?.retry_at_ms != null && (
        <p>
          <Retry at={delivery.retry_at_ms} />
        </p>
      )}
      {delivery?.error && delivery.last_success_ms != null && (
        <p className="text-muted-foreground" title={stamp(delivery.last_success_ms)}>
          {t("notifications.delivery.last_accepted", { when: ago(delivery.last_success_ms) })}
        </p>
      )}
      {!!delivery?.dropped && <p className="text-warning-text">{t("notifications.delivery.dropped", { count: delivery.dropped })}</p>}
      <p className="text-muted-foreground text-xs">{t("notifications.delivery.since_restart")}</p>
    </div>
  );
}
