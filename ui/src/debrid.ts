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

/** Whether the files of an account in this state can play. A spent allowance holds new torrents, and maybe files. */
export const serves = (state: AccountState) => state === "ready" || state === "quota";

/** Whether trying the account again can bring it back without a change to its settings. A rejected token stays rejected. */
export const canReconnect = (state: AccountState) => state === "checking" || state === "plan";

export type AccountHealth = Schemas["HostedAccountHealth"];
type FileState = Schemas["HostedFileState"];

/** Files that an account cannot be relied on for. One that nobody has checked yet is no trouble. */
export const inTrouble = (files: AccountHealth["files"]) => files.total - files.available - files.unchecked;

/**
 * How many files of serving accounts a person can do something about: lost, back again, or a read of them failed. Files
 * that only wait for another check are left to Health. An account that serves nothing says so itself.
 */
export const troubledFiles = (accounts: AccountView[] | undefined) =>
  accounts?.reduce((n, a) => n + (serves(a.state) ? a.troubled_files : 0), 0) ?? 0;

/** Whether the next step for an account is on the Debrid page. */
export const needsSettings = (action: Schemas["HostedAction"]) => action === "reconnect" || action === "enable_account" || action === "add_account";

export function accountTone(account: Pick<AccountHealth, "serves" | "files" | "failed">): Tone {
  const { missing, read_failed } = account.files;
  if (!account.serves || missing + read_failed > 0) return "destructive";
  return inTrouble(account.files) > 0 || account.failed != null ? "warning" : "success";
}

export const fileStates: Record<FileState, MessageKey> = {
  available: "hosted.state.available",
  unchecked: "hosted.state.unchecked",
  unknown: "hosted.state.unknown",
  unavailable: "hosted.state.unavailable",
  returned: "hosted.state.returned",
  read_failed: "hosted.state.read_failed",
  suspected: "hosted.state.suspected",
  missing: "hosted.state.missing",
  account_down: "hosted.state.account_down",
};

export const fileTones: Record<FileState, Tone> = {
  available: "success",
  unchecked: "muted",
  unknown: "warning",
  unavailable: "warning",
  returned: "warning",
  read_failed: "destructive",
  suspected: "warning",
  missing: "destructive",
  account_down: "destructive",
};

export const checkTones: Record<Schemas["AccessResult"], Tone> = {
  works: "success",
  partial: "warning",
  read_failed: "destructive",
  not_there: "destructive",
  unknown: "warning",
  account_down: "destructive",
};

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
