// What the pages share about debrid accounts and the apps that send torrents to them. Pure, so Node runs it as it is:
// `npm test`.
import type { Schemas } from "./api/client";
import type { MessageKey } from "./i18n";

export type Service = Schemas["DebridService"];
export type AccountView = Schemas["DebridAccountView"];
export type AccountState = Schemas["DebridState"];
export type TorrentClient = Schemas["TorrentClient"];

export const services: Service[] = ["torbox", "real_debrid"];

/** The product names, the same in every language. */
export const serviceNames: Record<Service, string> = { torbox: "TorBox", real_debrid: "Real-Debrid" };

/** Where each service shows its API token. */
export const tokenPages: Record<Service, string> = {
  torbox: "https://torbox.app/settings",
  real_debrid: "https://real-debrid.com/apitoken",
};

/** The tones of `Status` that a state of an account can have. */
type Tone = "success" | "warning" | "destructive" | "primary" | "muted";

// The tables below hold message IDs. The component that shows one calls `t()` on it.

export const accountStates: Record<AccountState, MessageKey> = {
  ready: "debrid.state.ready",
  checking: "debrid.state.checking",
  unauthorized: "debrid.state.unauthorized",
  plan: "debrid.state.plan",
  quota: "debrid.state.quota",
  disabled: "debrid.state.disabled",
  removed: "debrid.state.removed",
};

export const accountTones: Record<AccountState, Tone> = {
  ready: "success",
  checking: "primary",
  unauthorized: "destructive",
  plan: "destructive",
  quota: "warning",
  disabled: "muted",
  removed: "muted",
};

/** Whether the files of an account in this state play. A spent allowance only holds new torrents. */
export const serves = (state: AccountState) => state === "ready" || state === "quota";

/** Whether trying the account again can bring it back without a change to its settings. */
export const canReconnect = (state: AccountState) => state === "checking" || state === "unauthorized" || state === "plan";

/** What a service may do with a torrent it does not hold: refuse it, or download it. */
export type Policy = "strict" | "downloads";

export const policyId = (service: Service, policy: Policy) => `${service}_${policy}` as const;

/** The strict choice has another name at each service, because each can promise something else. */
export const policyTitles: Record<`${Service}_${Policy}`, MessageKey> = {
  torbox_strict: "torrent_clients.policy.torbox.strict",
  torbox_downloads: "torrent_clients.policy.downloads",
  real_debrid_strict: "torrent_clients.policy.real_debrid.strict",
  real_debrid_downloads: "torrent_clients.policy.downloads",
};

export const policyBlurbs: Record<`${Service}_${Policy}`, MessageKey> = {
  torbox_strict: "torrent_clients.policy.torbox.strict_blurb",
  torbox_downloads: "torrent_clients.policy.torbox.downloads_blurb",
  real_debrid_strict: "torrent_clients.policy.real_debrid.strict_blurb",
  real_debrid_downloads: "torrent_clients.policy.real_debrid.downloads_blurb",
};

/** The same choice for a torrent added by hand, where no Arr goes on to another release. */
export const addBlurbs: Record<`${Service}_${Policy}`, MessageKey> = {
  torbox_strict: "torrents.add.policy.torbox_strict",
  torbox_downloads: "torrents.add.policy.torbox_downloads",
  real_debrid_strict: "torrents.add.policy.real_debrid_strict",
  real_debrid_downloads: "torrents.add.policy.real_debrid_downloads",
};

/**
 * The choice to suggest. An Arr takes the next release seconds after a refusal, but an accepted download that fails
 * later waits for a person, so refusing is better wherever it still lets something through. Real-Debrid does not say
 * what it has cached: there it refuses nearly everything, which only suits an install with Usenet beside it.
 */
export const suggestedPolicy = (service: Service, usenet: boolean): Policy =>
  service === "torbox" || usenet ? "strict" : "downloads";

/** Whether this install has anything to do with torrents, so their pages show. */
export const usesTorrents = (settings: Pick<Schemas["Settings"], "debrid" | "torrents">) =>
  settings.debrid.accounts.length > 0 || settings.torrents.clients.length > 0;

/** Why an app's torrents are all refused, or `null` when they are not. */
export function refusesAll(client: Pick<TorrentClient, "account" | "downloads">): "no_account" | "no_choice" | null {
  if (!client.account) return "no_account";
  return client.downloads == null ? "no_choice" : null;
}

/**
 * The saves that store `next` over `saved`. Moving a login to another account clears its choice about downloads on the
 * server, whatever the same save says, so that choice goes after the account, in a save of its own.
 */
export function clientSaves(saved: TorrentClient | undefined, next: TorrentClient): TorrentClient[] {
  const moves = !!saved?.account && !!next.account && saved.account !== next.account;
  return moves && next.downloads != null ? [{ ...next, downloads: null }, next] : [next];
}

/** A username from the name of an app: "Sonarr 4K" gives "sonarr-4k", and a number when another login has that. */
export function usernameFor(name: string, taken: readonly string[]): string {
  const base =
    name
      .normalize("NFD")
      .replace(/\p{M}/gu, "")
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-+|-+$/g, "") || "app";
  const used = new Set(taken.map((other) => other.toLowerCase()));
  for (let n = 1; ; n++) {
    const candidate = n === 1 ? base : `${base}-${n}`;
    if (!used.has(candidate)) return candidate;
  }
}
