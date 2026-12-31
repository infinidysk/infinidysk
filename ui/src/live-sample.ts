import { type QueryClient, useQuery } from "@tanstack/react-query";
import { api, body, type Schemas } from "./api/client";

export type Live = Schemas["LiveView"];

const liveKey = ["live"];
const shown = (client: QueryClient) => client.getQueryData<Live>(liveKey);

/**
 * Shows a sample that the stream brought. Returns false for one older than what is on screen: a proxy can let go of
 * samples that it held back after a request has brought a newer one, and then the stream is not live yet.
 */
export function showStreamed(client: QueryClient, sample: Live) {
  if (sample.at < (shown(client)?.at ?? 0)) return false;
  client.setQueryData(liveKey, sample);
  return true;
}

/** Shows the answer to a request that was made just now. It is the newest there is, also after the server's clock was set back. */
export const showAnswer = (client: QueryClient, sample: Live) => void client.setQueryData(liveKey, sample);

/** The newest sample. `useLiveUpdates` keeps it fresh; the request here only fills the first paint. */
export const useLive = () =>
  useQuery({
    queryKey: liveKey,
    queryFn: async ({ client }) => {
      const sample = await body(api.GET("/api/v1/live"));
      // Another one may have come while this was on its way.
      const other = shown(client);
      return other && other.at > sample.at ? other : sample;
    },
    staleTime: Infinity,
  });
