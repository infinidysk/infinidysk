import { Alert, Button, Icon } from "~/components/ui";
import { useDismissed } from "~/utils/use-dismissed";

const REPO_URL = "https://github.com/infinidysk/infinidysk";
export const GITHUB_STAR_NOTICE_KEY = "github-star-notice-dismissed";

/** Dismissible suggestion to star the repo. Same wording as the 2.x Overview. */
export function GithubStarNotice() {
  const [dismissed, dismiss] = useDismissed(GITHUB_STAR_NOTICE_KEY);
  if (dismissed) return null;

  return (
    <Alert
      role="status"
      variant="info"
      className="alert-soft mb-4 grid-cols-[auto_minmax(0,1fr)_auto] items-start gap-3 border border-info/30 text-sm shadow-sm"
    >
      <Icon name="star" className="mt-0.5 shrink-0 text-info !text-[22px]" />
      <div className="min-w-0">
        <p className="font-semibold">Enjoying infinidysk?</p>
        <div className="mt-0.5 flex flex-wrap items-center gap-x-3 gap-y-2 text-base-content/80">
          <span>
            GitHub stars help increase our CodeRabbit review rate limits and make the project easier
            to discover.
          </span>
          <a
            href={REPO_URL}
            target="_blank"
            rel="noreferrer"
            className="btn btn-sm btn-outline gap-2 max-sm:min-h-11"
          >
            <Icon name="star" /> Star on GitHub
          </a>
        </div>
      </div>
      <Button
        variant="ghost"
        aria-label="Dismiss GitHub star notice"
        className="btn-square -my-1 -mr-1 text-current max-sm:min-w-11"
        onClick={dismiss}
      >
        <Icon name="close" />
      </Button>
    </Alert>
  );
}
