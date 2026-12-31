import { useQuery } from "@tanstack/react-query";
import { api, body } from "./api/client";
import { usesTorrents } from "./debrid";
import { useSettings } from "./settings";

/** How many torrent jobs are not finished. */
export function useActiveTorrents(): number {
  const page = useQuery({
    queryKey: ["torrents", "count"],
    queryFn: () => body(api.GET("/api/v1/torrents", { params: { query: { list: "active", limit: 1 } } })),
  });
  return page.data?.total ?? 0;
}

export const DEBRID_ACCOUNTS = ["debrid", "accounts"];

/** How each debrid account is doing. The server answers from what it knows and asks no service. */
export function useDebridAccounts(refetchInterval: number | false = 30_000) {
  return useQuery({
    queryKey: DEBRID_ACCOUNTS,
    queryFn: () => body(api.GET("/api/v1/debrid/accounts")),
    refetchInterval,
  });
}

/** Whether every file comes from a debrid account. False until the settings say so. */
export function useDebridOnly(): boolean {
  const settings = useSettings().data?.settings;
  return !!settings && settings.providers.length === 0 && usesTorrents(settings);
}
