import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api, body, HttpError, type Schemas } from "./api/client";
import i18n from "./i18n";

export type Settings = Schemas["Settings"];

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
 * Changes only the given settings, on top of the `revision` they were read at, so a stale
 * page never reverts what someone else saved meanwhile. A conflict reloads the settings.
 */
export function usePatchSettings() {
  const client = useQueryClient();
  const show = (view: Schemas["SettingsView"], sent: string) => {
    const cached = client.getQueryData<Schemas["SettingsView"]>(["settings"])?.revision;
    client.setQueryData(["settings"], view);
    // A read still on its way may be older than `view`, and one that landed since the send may be newer. Read again.
    if (client.isFetching({ queryKey: ["settings"] }) || (cached !== sent && cached !== view.revision)) {
      void client.invalidateQueries({ queryKey: ["settings"] });
    }
  };
  return useMutation({
    mutationFn: async ({ revision, changes }: { revision: string; changes: Partial<Settings> }) => {
      try {
        return await body(api.PATCH("/api/v1/settings", { body: { revision, changes } }));
      } catch (error) {
        if (!(error instanceof HttpError) || error.status !== 409) throw error;
        // Reloaded before the user is asked to retry, so the retry carries the new revision.
        let fresh;
        try {
          fresh = await body(api.GET("/api/v1/settings"));
        } catch {
          throw new StaleSettings(409, i18n.t("settings.conflict.reload_failed"));
        }
        // Still the same revision: the server refused the change itself, such as a bucket that needs a passed test.
        if (fresh.revision === revision) throw error;
        show(fresh, revision);
        throw new StaleSettings(409, i18n.t("settings.conflict.reloaded"));
      }
    },
    onError: (_, { changes }) => {
      // A bucket change commits after the settings are saved, so a failure may follow a save that went through.
      if (changes.par2_bucket) {
        void client.invalidateQueries({ queryKey: ["settings"] });
        void client.invalidateQueries({ queryKey: ["par2"] });
      }
    },
    onSuccess: (view, { revision, changes }) => {
      show(view, revision);
      if (changes.par2_bucket) {
        void client.invalidateQueries({ queryKey: ["par2"] });
        void client.invalidateQueries({ queryKey: ["par2-jobs"] });
      }
      void client.invalidateQueries({ queryKey: ["auth"] });
      // Turning the version check off or on changes the offer the sidebar and System show.
      if (changes.update) {
        void client.invalidateQueries({ queryKey: ["status"] });
        void client.invalidateQueries({ queryKey: ["update"] });
      }
    },
  });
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

/**
 * Polls until a new process answers. `before` is `started_ms` from before the request;
 * `attempt` is the id the restore or undo request returned. Uses only server values: the
 * browser clock is never compared with a server time.
 */
export async function waitForRestart(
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
