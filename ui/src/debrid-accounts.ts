import { useQuery } from "@tanstack/react-query";
import { api, body } from "./api/client";

export const DEBRID_ACCOUNTS = ["debrid", "accounts"];

/** How each debrid account is doing. The server answers from what it knows and asks no service. */
export function useDebridAccounts(refetchInterval: number | false = 30_000) {
  return useQuery({
    queryKey: DEBRID_ACCOUNTS,
    queryFn: () => body(api.GET("/api/v1/debrid/accounts")),
    refetchInterval,
  });
}
