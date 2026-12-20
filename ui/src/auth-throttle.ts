/** Seconds to count down after a sign-in or setup refusal, from Retry-After (seconds or an HTTP date). */
export function signInWait(status: number, retryAfter: string | null, now: number): number | null {
  if (status !== 429 || !retryAfter?.trim()) return null;
  const seconds = Number(retryAfter);
  const wait = Number.isFinite(seconds) ? seconds : (Date.parse(retryAfter) - now) / 1000;
  // A one-second wait can also mean a busy client or a full sign-in table. Keep the server's
  // explanation for those and for invalid dates (NaN).
  return wait > 1 ? wait : null;
}
