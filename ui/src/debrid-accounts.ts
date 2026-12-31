import { useQuery } from "@tanstack/react-query";
import { api, body } from "./api/client";
import { usesTorrents } from "./debrid";
import { useSettings } from "./settings";

/** Whether this install has a debrid account or a torrent login. One that has neither is asked nothing about torrents. */
export function useUsesTorrents(): boolean {
  const settings = useSettings().data?.settings;
  return !!settings && usesTorrents(settings);
}

const count = (list: "active" | "finished") =>
  body(api.GET("/api/v1/torrents", { params: { query: { list, limit: 1 } } })).then((page) => page.total);

/** How many torrent jobs are not finished. */
export function useActiveTorrents(): number {
  return useQuery({ queryKey: ["torrents", "count", "active"], queryFn: () => count("active"), enabled: useUsesTorrents() }).data ?? 0;
}

/** Whether the Queue has a torrent list: jobs outlive the account and the login they came with. */
export function useTorrentTab(): boolean {
  const settings = useSettings().data?.settings;
  const uses = useUsesTorrents();
  const ask = !!settings && !uses;
  const active = useQuery({ queryKey: ["torrents", "count", "active"], queryFn: () => count("active"), enabled: !!settings });
  const finished = useQuery({ queryKey: ["torrents", "count", "finished"], queryFn: () => count("finished"), enabled: ask });
  return uses || (ask && !!(active.data || finished.data));
}

/** Whether a person has paused all torrents. */
export function useTorrentsPaused(): boolean {
  const paused = useQuery({
    queryKey: ["torrents", "paused"],
    queryFn: () => body(api.GET("/api/v1/torrents/paused")),
    enabled: useUsesTorrents(),
  });
  return !!paused.data?.paused;
}

export const DEBRID_ACCOUNTS = ["debrid", "accounts"];

/**
 * How each debrid account is doing. The server answers from what it knows and asks no service. `always` asks without an
 * account in the settings too, for files of one that was removed.
 */
export function useDebridAccounts(refetchInterval: number | false = 30_000, always = false) {
  const uses = useUsesTorrents();
  return useQuery({
    queryKey: DEBRID_ACCOUNTS,
    queryFn: () => body(api.GET("/api/v1/debrid/accounts")),
    refetchInterval,
    enabled: uses || always,
  });
}

/** Whether every file comes from a debrid account. False until the settings say so. */
export function useDebridOnly(): boolean {
  const settings = useSettings().data?.settings;
  return !!settings && settings.providers.length === 0 && usesTorrents(settings);
}
