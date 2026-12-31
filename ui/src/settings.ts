import { useEffect, useRef, useSyncExternalStore } from "react";
import { type QueryClient, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api, body, HttpError, type Schemas } from "./api/client";
import i18n from "./i18n";
import { expectRestart } from "./connection";

export type Settings = Schemas["Settings"];

/** The history state of a link to a whole category, so its title takes the focus. */
export const TO_TITLE = { settings: "title" };

/** `refetchInterval` reloads the settings while the page is open, for pages that must notice changes made elsewhere. */
export function useSettings(refetchInterval?: number) {
  return useQuery({ queryKey: ["settings"], queryFn: () => body(api.GET("/api/v1/settings")), refetchInterval });
}

export function useCatalog() {
  return useQuery({
    queryKey: ["catalog"],
    queryFn: () => body(api.GET("/api/v1/catalog")),
    staleTime: Infinity,
  });
}

/** A save refused because the settings changed elsewhere. Its message is the page's own, translated. */
export class StaleSettings extends HttpError {}

/**
 * One entry of a settings list, open in an editor. A new entry is not `saved`; it is `stored` once the list held it
 * anyway. `revision` is the one the draft is based on.
 */
export type Editing<T> = { initial: T; saved: boolean; stored?: boolean; revision: string };

/**
 * Why a draft must not be saved any more, given the entry the server holds `now`: someone changed or removed it
 * since the editor opened. A new entry that is already there was stored by a save that lost its reply. It stays
 * `stored` when someone then removes it, so adding it again does not bring it back.
 */
export function staleEntry<T>(editing: Editing<T>, now: T | undefined): "changed" | "removed" | null {
  if (!editing.saved) return now ? "changed" : editing.stored ? "removed" : null;
  if (!now) return "removed";
  return JSON.stringify(now) === JSON.stringify(editing.initial) ? null : "changed";
}

/**
 * The revision to save an open draft on. A secret saved elsewhere comes back masked like the old one, so `staleEntry`
 * cannot see it. A draft that replaces the secret goes on the revision it is based on: the server refuses it once if
 * anything changed, and only saving again (see `rebased`) replaces the secret.
 */
export const draftRevision = (editing: Editing<unknown>, replacesSecret: boolean, latest: string) =>
  editing.saved && replacesSecret ? editing.revision : latest;

/** `editing` once the user was told that the settings changed: the next save goes on top of them. */
export function rebased<T>(editing: Editing<T>, client: QueryClient): Editing<T> {
  const latest = client.getQueryData<Schemas["SettingsView"]>(["settings"])?.revision;
  return latest ? { ...editing, revision: latest } : editing;
}

export const isObject = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v);

/** `doc` with `changes` on top, merged like the server does: objects merge, anything else is replaced. */
const merged = (doc: unknown, changes: unknown): unknown =>
  isObject(doc) && isObject(changes)
    ? { ...doc, ...Object.fromEntries(Object.entries(changes).map(([key, value]) => [key, merged(doc[key], value)])) }
    : changes;

// Outside the components, because the cached settings outlive the page that sent the save. All saves share it.
let unreadSince = 0;
let pendingSaves = 0;
const unreadListeners = new Set<() => void>();

function setUnreadSince(at: number) {
  unreadSince = at;
  for (const listener of unreadListeners) listener();
}

function countPendingSave(by: 1 | -1) {
  pendingSaves += by;
  for (const listener of unreadListeners) listener();
}

function subscribeUnread(listener: () => void) {
  unreadListeners.add(listener);
  return () => unreadListeners.delete(listener);
}

/**
 * Changes only the given settings, on top of the `revision` they were read at, so a stale
 * page never reverts what someone else saved meanwhile. A conflict reloads the settings.
 * Any other failure may follow a save that was stored, so it reads the settings again too.
 * `unreadSince` is when a save last failed without a read that tells what the server stored: until
 * the settings are read after it, nobody knows. While any save runs it is `Infinity`, since no read settles that.
 */
export function usePatchSettings() {
  const client = useQueryClient();
  const since = useSyncExternalStore(subscribeUnread, () => (pendingSaves > 0 ? Infinity : unreadSince));
  const mounted = useRef(false);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  /**
   * Shows the answer to a request sent at `asked`, on top of the revision `sent`. It counts as read at `asked`, not
   * now: an answer that arrives late does not tell how a save that failed in the meantime ended.
   */
  const show = (view: Schemas["SettingsView"], sent: string, asked: number) => {
    const before = client.getQueryState<Schemas["SettingsView"]>(["settings"]);
    const cached = before?.data?.revision;
    const known = cached === view.revision;
    client.setQueryData(["settings"], view, { updatedAt: known ? Math.max(asked, before?.dataUpdatedAt ?? 0) : asked });
    // A read that landed since the send may be newer than `view`, so nobody knows until the next one.
    const outdated = !known && cached !== sent;
    if (outdated) setUnreadSince(Math.max(unreadSince, asked));
    // A read still on its way may be older than `view`. Read again.
    if (outdated || client.isFetching({ queryKey: ["settings"] })) void client.invalidateQueries({ queryKey: ["settings"] });
  };
  /** Reads again what the server derives from the settings, once they are known to have changed. */
  const refreshDependents = (changes: Partial<Settings>) => {
    void client.invalidateQueries({ queryKey: ["auth"] });
    if (changes.debrid || changes.torrents) void client.invalidateQueries({ queryKey: ["debrid"] });
    // Turning the version check off or on changes the offer the sidebar and System show.
    if (changes.update) {
      void client.invalidateQueries({ queryKey: ["status"] });
      void client.invalidateQueries({ queryKey: ["update"] });
    }
  };
  const mutation = useMutation({
    onMutate: () => {
      countPendingSave(1);
      return Date.now();
    },
    mutationFn: async ({ revision, changes }: { revision: string; changes: Partial<Settings> }) => {
      try {
        return await body(api.PATCH("/api/v1/settings", { body: { revision, changes } }));
      } catch (error) {
        const status = error instanceof HttpError ? error.status : 0;
        const conflict = status === 409;
        const before = client.getQueryData<Schemas["SettingsView"]>(["settings"]);
        // A read from before the failure must not land later and pass for one that saw how the save ended.
        await client.cancelQueries({ queryKey: ["settings"] });
        const asked = Date.now();
        let fresh;
        try {
          // Limited, so a server that stopped answering does not hold back the save error.
          fresh = await body(api.GET("/api/v1/settings", { signal: AbortSignal.timeout(POLL_REQUEST_MS) }));
        } catch {
          // The save error is the one to report.
        }
        const moved = !!fresh && fresh.revision !== revision;
        // The server refused the change itself, such as a bucket that needs a passed test. After a 502 or a lost
        // connection the same revision proves nothing: the server may still be working on the save.
        const refused = status >= 400 && status < 500 && !!fresh && !moved;
        // Exactly this change on top of what the page had. Anything else may be someone else's, and taking it in here
        // would let the next save overwrite it: left out, that save gets a 409. A new secret comes back masked, so it
        // is left out too. ponytail: someone else's new secret looks the same as the old one here. Telling them apart
        // needs the server to name the save that made a revision.
        const stored =
          moved && before?.revision === revision && JSON.stringify(fresh?.settings) === JSON.stringify(merged(before.settings, changes));
        // A bucket test only counts on the revision the page has, so a bucket change always takes in the new one.
        // So does a save whose page is gone: no draft is left to protect, and on a moved revision the server can no
        // longer store it.
        if (fresh && (conflict || refused || stored || (moved && (changes.par2_bucket || !mounted.current)))) {
          show(fresh, revision, asked);
        } else setUnreadSince(Date.now());
        // The save may be what moved the revision, even when a masked secret hides that.
        if (moved) refreshDependents(changes);
        if (!conflict || refused) throw error;
        // Reloaded before the user is asked to retry, so the retry carries the new revision.
        throw new StaleSettings(409, fresh ? i18n.t("settings.conflict.reloaded") : i18n.t("settings.conflict.reload_failed"));
      }
    },
    onError: (_, { changes }) => {
      // A bucket change commits after the settings are saved, so a failure may follow a save that went through.
      if (changes.par2_bucket) void client.invalidateQueries({ queryKey: ["par2"] });
    },
    onSuccess: (view, { revision, changes }, asked) => {
      show(view, revision, asked);
      if (changes.par2_bucket) {
        void client.invalidateQueries({ queryKey: ["par2"] });
        void client.invalidateQueries({ queryKey: ["par2-jobs"] });
      }
      refreshDependents(changes);
    },
    onSettled: () => countPendingSave(-1),
  });
  return { ...mutation, unreadSince: since };
}

/** The server sends this in place of stored secrets. */
export const MASK = "********";

/** Keeps password managers from filling or saving API keys. */
export const notAPassword = {
  autoComplete: "off",
  "data-1p-ignore": true,
  "data-lpignore": "true",
  "data-form-type": "other",
  "data-bwignore": true,
} as const;

const RESTART_WAIT_MS = 5 * 60_000;
// One poll request; a process that accepts the connection but never answers must not stall the wait.
const POLL_REQUEST_MS = 10_000;

export type Restarted = "restarted" | "signed-out";

/** `pollForRestart`, during which the page does not call the silence of the server a problem. */
export async function waitForRestart(...args: Parameters<typeof pollForRestart>): Promise<Restarted> {
  const over = expectRestart();
  try {
    return await pollForRestart(...args);
  } finally {
    over();
  }
}

/**
 * Polls until a new process answers. `before` is `started_ms` from before the request;
 * `attempt` is the id the restore or undo request returned. Uses only server values: the
 * browser clock is never compared with a server time.
 */
async function pollForRestart(
  before: number,
  opts: {
    attempt?: string;
    pollMs?: number;
    deadlineMs?: number;
    onProgress?: (running: Schemas["LiveMaintenance"] | null) => void;
  } = {},
): Promise<Restarted> {
  const { attempt, pollMs = 1000, deadlineMs = RESTART_WAIT_MS, onProgress } = opts;
  // Set once the old process may be gone; a reported `staging` attempt clears it.
  let deadline: number | null = null;
  const start = () => {
    deadline ??= Date.now() + deadlineMs;
  };
  // `null` when the request did not reach a process.
  const get = async <T>(request: Promise<{ data?: T; response: Response }>) => {
    try {
      const { data, response } = await request;
      return { data, status: response.status };
    } catch {
      return null;
    }
  };
  for (;;) {
    if (deadline != null && Date.now() >= deadline) throw new Error(i18n.t("settings.restart.timeout"));
    await new Promise((resolve) => setTimeout(resolve, pollMs));
    const status = await get(api.GET("/api/v1/status", { signal: AbortSignal.timeout(POLL_REQUEST_MS) }));
    if (status?.status === 401) return "signed-out";
    if (!status || status.status >= 500 || !status.data) {
      start();
      continue;
    }
    if (status.data.started_ms !== before) return "restarted";
    const maintenance = await get(api.GET("/api/v1/maintenance", { signal: AbortSignal.timeout(POLL_REQUEST_MS) }));
    if (maintenance?.status === 401) return "signed-out";
    if (maintenance?.data) onProgress?.(maintenance.data.running ?? null);
    let staging = false;
    if (attempt) {
      const backups = await get(api.GET("/api/v1/backups", { signal: AbortSignal.timeout(POLL_REQUEST_MS) }));
      if (backups?.status === 401) return "signed-out";
      const mine = backups?.data?.attempt?.id === attempt ? backups.data.attempt : null;
      if (mine?.state === "failed") throw new Error(mine.reason ?? i18n.t("settings.restore_failed"));
      staging = mine?.state === "staging";
    }
    if (staging) deadline = null;
    else start();
  }
}

/** Restarts the server and resolves once the new process answers. */
export function useRestart() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async () => {
      const before = (await body(api.GET("/api/v1/status"))).started_ms;
      await body(api.POST("/api/v1/restart"));
      if ((await waitForRestart(before)) === "signed-out") window.location.reload();
    },
    onSuccess: () => void client.invalidateQueries(),
  });
}

/** A v4 UUID; `crypto.randomUUID` is missing on plain-HTTP LAN addresses. */
export function uuid(): string {
  const b = crypto.getRandomValues(new Uint8Array(16));
  b[6] = (b[6]! & 0x0f) | 0x40;
  b[8] = (b[8]! & 0x3f) | 0x80;
  const hex = Array.from(b, (x) => x.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

/**
 * Copies text that is still loading, such as a stored key. Safari refuses a clipboard write that starts after an
 * await, so the write starts now, inside the click, and the text fills it in when it arrives. Without
 * `ClipboardItem` (plain-HTTP LAN addresses, older browsers) it falls back to `copyText` once the text is in.
 */
export async function copyPending(text: Promise<string>): Promise<void> {
  if (navigator.clipboard?.write && typeof ClipboardItem !== "undefined") {
    const blob = text.then((t) => new Blob([t], { type: "text/plain" }));
    return navigator.clipboard.write([new ClipboardItem({ "text/plain": blob })]);
  }
  return copyText(await text);
}

/** Copies `text`; `navigator.clipboard` is missing on plain-HTTP LAN addresses. */
export async function copyText(text: string): Promise<void> {
  if (navigator.clipboard) return navigator.clipboard.writeText(text);
  const active = document.activeElement;
  const node = document.createElement("textarea");
  node.value = text;
  node.readOnly = true;
  node.style.cssText = "position:fixed;top:0;left:0;opacity:0;font-size:16px";
  // Keep the temporary control inside the modal's focus trap.
  (active?.closest('[role="dialog"]') ?? document.body).append(node);
  let copied = false;
  try {
    node.focus({ preventScroll: true });
    node.select();
    copied = document.execCommand("copy");
  } catch {
    copied = false;
  } finally {
    node.remove();
    if (active instanceof HTMLElement) active.focus({ preventScroll: true });
  }
  if (copied) return;
  window.prompt(i18n.t("settings.copy.prompt"), text);
  throw new Error(i18n.t("settings.copy.blocked"));
}
