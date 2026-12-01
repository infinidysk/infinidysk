import { Alert, Button, Icon } from "~/components/ui";
import { useDismissed } from "~/utils/use-dismissed";

const UPGRADE_URL = "https://www.infinidysk.com/v2/upgrade/";
// A new key, so users who dismissed the beta notice still see the release.
export const V2_GA_NOTICE_KEY = "v2-ga-notice-dismissed";

/** Dismissible notice that 2.0 is released. Kept apart from the update check: 2.x needs a migration. */
export function V2GaNotice() {
  const [dismissed, dismiss] = useDismissed(V2_GA_NOTICE_KEY);
  if (dismissed) return null;

  return (
    <Alert
      role="status"
      variant="info"
      className="alert-soft mb-4 grid-cols-[auto_minmax(0,1fr)_auto] items-start gap-3 border border-info/30 text-sm shadow-sm"
    >
      <Icon name="rocket_launch" className="mt-0.5 shrink-0 text-info !text-[22px]" />
      <div className="min-w-0">
        <p className="font-semibold">infinidysk 2.0 is out</p>
        <p className="mt-0.5 text-base-content/80">
          2.0 is a rewrite in Rust with a built-in mount. In our benchmarks it uses about 70% less
          CPU than 1.x for the same streams.
        </p>
        <p className="mt-1 text-base-content/80">
          This install stays on 1.x and keeps getting bug fixes. The upgrade is not automatic: it
          takes a few manual steps.{" "}
          <a href={UPGRADE_URL} target="_blank" rel="noreferrer" className="link font-semibold">
            How to upgrade to 2.0
          </a>
        </p>
      </div>
      <Button
        variant="ghost"
        aria-label="Dismiss"
        className="btn-square -my-1 -mr-1 text-current max-sm:min-w-11"
        onClick={dismiss}
      >
        <Icon name="close" />
      </Button>
    </Alert>
  );
}
