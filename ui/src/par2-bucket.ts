// PAR2 bucket settings rules. Pure, so Node runs them as they are: `npm test`.
import type { Schemas } from "./api/client";

export type Bucket = Schemas["Par2Bucket"];
export type BucketCheck = Schemas["BucketCheck"];

/** The server sends this in place of stored keys: `MASK` in `settings.ts`, repeated so Node runs this file alone. */
const MASK = "********";

export const BUCKET_EXPERIMENT = "par2-bucket";

/** Everything that decides where requests go and as whom; the server binds a passed test to these. */
const CONNECTION = ["endpoint", "bucket", "region", "prefix", "path_style", "access_key_id", "secret_access_key"] as const;

/** Equal for drafts the server would test as the same connection; stricter where it normalizes (a retyped key). */
export const sameConnection = (a: Bucket, b: Bucket) =>
  JSON.stringify(CONNECTION.map((k) => a[k])) === JSON.stringify(CONNECTION.map((k) => b[k]));

/** Where kept keys go, normalized like the server closely enough to warn before a request. */
function destination(b: Bucket): string {
  const endpoint = b.endpoint.trim().toLowerCase().replace(/\/$/, "").replace(/:443$/, "");
  const folders = b.prefix.trim().replace(/^\/+/, "").replace(/\/$/, "");
  return JSON.stringify([endpoint, b.bucket.trim(), b.region.trim(), folders && `${folders}/`, b.path_style]);
}

/** Saved repairs can still need the bucket when PAR2 repair is off. */
export function bucketVisibility(view: Pick<Schemas["SettingsView"], "experiments" | "env_experiments" | "settings">) {
  if (!view.experiments.some((e) => e.name === BUCKET_EXPERIMENT)) return "hidden";
  return view.settings.experiments.includes(BUCKET_EXPERIMENT) || view.env_experiments.includes(BUCKET_EXPERIMENT) || view.settings.par2_bucket.enabled
    ? "settings"
    : "link";
}

/**
 * What a draft needs before a save. Turning the bucket on, or changing where or as whom it connects while on, needs
 * a passed test of exactly these settings at the current settings `revision`. `tested` is the latest test: the
 * draft it sent and the server's answer.
 */
export function bucketGate(saved: Bucket, revision: string, draft: Bucket, tested: { bucket: Bucket; check: BucketCheck } | undefined) {
  const same = tested && sameConnection(tested.bucket, draft) ? tested.check : undefined;
  // Any save since the test moves the revision, and the server then needs a new test.
  const result = same?.revision === revision ? same : undefined;
  const needsTest = draft.enabled && (!saved.enabled || !sameConnection(draft, saved));
  return {
    result,
    stale: !!same && !result,
    needsTest,
    blocked: needsTest && !result?.ok,
    turningOff: saved.enabled && !draft.enabled,
  };
}

export type BucketGate = ReturnType<typeof bucketGate>;

/**
 * Why the draft's keys cannot be sent. A kept (masked) key goes only to the destination it was saved for, and a kept
 * secret only with its saved key ID; the server refuses anything else. A key set by an environment variable is kept
 * whatever the draft says.
 */
export function keyProblem(draft: Bucket, saved: Bucket, locked: { keyId: boolean; secret: boolean }): "moved" | "env_moved" | "rekeyed" | null {
  const kept = (field: "access_key_id" | "secret_access_key", env: boolean) => (draft[field] === MASK || env) && saved[field] !== "";
  const keyIdKept = kept("access_key_id", locked.keyId);
  const secretKept = kept("secret_access_key", locked.secret);
  if ((keyIdKept || secretKept) && destination(draft) !== destination(saved)) return locked.keyId || locked.secret ? "env_moved" : "moved";
  // A new key ID with the saved secret would pair the secret with another account.
  if (!keyIdKept && draft.access_key_id !== "" && secretKept && !locked.secret) return "rekeyed";
  return null;
}
