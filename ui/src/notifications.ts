// Notification destination and delivery rules. Pure, so Node runs them as they are: `npm test`.
import type { Schemas } from "./api/client";

export type Destination = Schemas["NotificationDestination"];
export type Service = Schemas["Destination"];
export type Kind = Service["kind"];
export type NotificationEvent = Schemas["NotificationEvent"];
/** A text field of a service. `topic_id` is a number, and `kind` is not a field. */
export type TextField = "url" | "token" | "chat_id" | "topic" | "user_key" | "secret";

/** A destination ID can outlive its receiver. Only pair a report with the settings it describes. */
export function currentReport(report: Schemas["NotificationReport"] | undefined, revision: string | undefined) {
  return report?.revision === revision ? report : undefined;
}

/** The server sends this in place of stored values: `MASK` in `settings.ts`, repeated so Node runs this file alone. */
const MASK = "********";

/** The services, in the order the editor offers them. */
export const kinds: readonly Kind[] = ["discord", "slack", "telegram", "gotify", "ntfy", "pushover", "webhook"];

/** The text fields of each service, in the order the editor shows them. */
export const fields = {
  discord: ["url"],
  slack: ["url"],
  telegram: ["token", "chat_id"],
  gotify: ["url", "token"],
  ntfy: ["url", "topic", "token"],
  pushover: ["token", "user_key"],
  webhook: ["url", "secret"],
} as const satisfies Record<Kind, readonly TextField[]>;

export const fieldsOf = (kind: Kind): readonly TextField[] => fields[kind];

/** Text fields that may stay empty. */
export const optional = (kind: Kind, field: TextField) =>
  (kind === "ntfy" && field === "token") || (kind === "webhook" && field === "secret");

/** Services that may reach LAN and loopback addresses when the user allows it. */
export const allowsPrivate = (kind: Kind) => kind === "gotify" || kind === "ntfy" || kind === "webhook";

/** Every event, in the order the editor lists them. */
export const events: readonly NotificationEvent[] = [
  "queue.import.failed",
  "queue.import.completed",
  "health.action_needed",
  "health.recovered",
  "provider.unavailable",
  "provider.recovered",
];

/** What a new destination sends: problems and provider recovery, not routine completions. */
export const defaultEvents: readonly NotificationEvent[] = events.filter(
  (e) => e !== "queue.import.completed" && e !== "health.recovered",
);

export function blankService(kind: Kind): Service {
  switch (kind) {
    case "discord":
    case "slack":
      return { kind, url: "" };
    case "telegram":
      return { kind, token: "", chat_id: "", topic_id: null };
    case "gotify":
      return { kind, url: "", token: "" };
    case "ntfy":
      return { kind, url: "", topic: "", token: "" };
    case "pushover":
      return { kind, token: "", user_key: "" };
    case "webhook":
      return { kind, url: "", secret: "" };
  }
}

export function blankDestination(id: string): Destination {
  return { id, name: "", enabled: true, allow_private: false, events: [...defaultEvents], service: blankService("discord") };
}

/** The value of a text field, or `""` when the service has no such field. */
export function text(service: Service | undefined, field: TextField): string {
  const value = (service as Partial<Record<TextField, unknown>> | undefined)?.[field];
  return typeof value === "string" ? value : "";
}

/** `service` with one text field set. */
export function setText(service: Service, field: TextField, value: string): Service {
  return { ...service, [field]: value } as Service;
}

/** The stored form of what the user typed. A webhook secret is an HMAC key, so its spaces are part of it. */
export const entered = (field: TextField, value: string) => (field === "secret" ? value : value.trim());

/** The saved service, when the draft still has the saved kind, so its stored values apply. */
const savedService = (draft: Destination, saved: Destination | undefined) =>
  saved?.service.kind === draft.service.kind ? saved.service : undefined;

/**
 * Whether `field` may keep its stored value: the saved destination has one, the kind is the same, and the URL
 * that value belongs to is still the saved URL. The server never sends a stored token or secret to a new URL.
 */
export function keepsStored(draft: Destination, saved: Destination | undefined, field: TextField): boolean {
  const stored = savedService(draft, saved);
  if (text(stored, field) !== MASK) return false;
  return field === "url" || !fieldsOf(draft.service.kind).includes("url") || text(draft.service, "url") === MASK;
}

/** Whether `field` had a stored value that a new URL cleared, so the user must enter it again. */
export function needsReentry(draft: Destination, saved: Destination | undefined, field: TextField): boolean {
  if (optional(draft.service.kind, field) && field in draft.service) return false;
  return text(savedService(draft, saved), field) === MASK && !keepsStored(draft, saved, field) && text(draft.service, field) === "";
}

/**
 * `draft` with another service. Every value of the old service goes, and so does the choice to allow private
 * addresses. Going back to the saved kind brings back the saved values and choice.
 */
export function withKind(draft: Destination, saved: Destination | undefined, kind: Kind): Destination {
  const service = saved?.service.kind === kind ? saved.service : blankService(kind);
  return { ...draft, service, allow_private: allowsPrivate(kind) && saved?.service.kind === kind && saved.allow_private };
}

/**
 * `draft` with a new URL. A new URL clears the stored values that belong to the old one, so the user enters them
 * again; going back to the saved URL (`MASK`) brings back the ones the user has not replaced.
 */
export function withUrl(draft: Destination, saved: Destination | undefined, url: string): Destination {
  const stored = savedService(draft, saved);
  let service = setText(draft.service, "url", url);
  for (const field of fieldsOf(draft.service.kind)) {
    if (field === "url" || text(stored, field) !== MASK) continue;
    const now = text(service, field);
    // An omitted optional field was cleared by the URL change. An explicit
    // empty string means the user removed it, even if the URL changes back.
    if (url === MASK && now === "" && (!optional(service.kind, field) || !(field in service))) {
      service = setText(service, field, MASK);
    } else if (url !== MASK && now === MASK) {
      if (service.kind === "ntfy" && field === "token") delete service.token;
      else if (service.kind === "webhook" && field === "secret") delete service.secret;
      else service = setText(service, field, "");
    }
  }
  return { ...draft, service };
}

/** PATCH keeps omitted credentials. Send an explicit removal to a new URL, leaving the draft reversible. */
export function forSubmission(draft: Destination): Destination {
  const { service } = draft;
  if (service.kind === "ntfy" && service.url !== MASK && service.token === undefined)
    return { ...draft, service: { ...service, token: "" } };
  if (service.kind === "webhook" && service.url !== MASK && service.secret === undefined)
    return { ...draft, service: { ...service, secret: "" } };
  return draft;
}

/**
 * What stops a test from running: an empty required field, or a URL that does not parse, as a `type="url"` input
 * checks it. A stored value counts as filled.
 */
export function incomplete(service: Service): "missing" | "url" | null {
  const { kind } = service;
  if (fieldsOf(kind).some((f) => !optional(kind, f) && text(service, f).trim() === "")) return "missing";
  const url = text(service, "url").trim();
  if (fieldsOf(kind).includes("url") && url !== MASK && !URL.canParse(url)) return "url";
  return null;
}

/** Whether a test can run with these values. */
export const complete = (service: Service): boolean => incomplete(service) === null;
