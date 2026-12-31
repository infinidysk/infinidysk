import { useMutation, useQuery, useQueryClient, type UseQueryResult } from "@tanstack/react-query";
import { ExternalLink, Info, TriangleAlert } from "lucide-react";
import { Fragment, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { toast } from "sonner";
import { api, body, type Schemas } from "./api/client";
import { date } from "./format";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Failure, Loading, NotRefreshed, ReadFailure } from "./ui";

const RELEASE_URL = "https://github.com/infinidysk/infinidysk/releases/tag/v";
const MAX_RELEASES = 3;
const MAX_FEATURES = 8;

type Release = Schemas["Release"];
type ReleaseSection = Schemas["ReleaseSection"];

/** Renders one release section (heading and bullet list), optionally capped. */
export function ReleaseSectionBlock({ section, max }: { section: ReleaseSection; max?: number }) {
  const { t, i18n } = useTranslation();
  const visible = max !== undefined ? section.changes.slice(0, max) : section.changes;
  const hidden = section.changes.length - visible.length;
  return (
    <div className="mt-3">
      <h4 className="text-muted-foreground flex items-center gap-1.5 text-xs font-medium tracking-wide uppercase">
        {section.breaking && <TriangleAlert className="text-warning-text size-3.5" aria-hidden />}
        {section.title}
      </h4>
      <ul className="marker:text-muted-foreground mt-1.5 list-disc space-y-1 pl-5">
        {visible.map((change, i) => (
          // Some change texts hold long URLs with no break opportunity.
          <li key={i} className="text-pretty wrap-anywhere">
            {change.scope && <span className="text-muted-foreground font-mono text-xs">{change.scope}: </span>}
            {change.text}
            {change.links.map((link) => (
              <Fragment key={link.url}>
                {" "}
                <a
                  href={link.url}
                  target="_blank"
                  rel="noreferrer"
                  className="text-muted-foreground hover:text-foreground relative inline-block font-mono text-xs wrap-anywhere underline-offset-4 after:absolute after:inset-x-0 after:-inset-y-1 hover:underline"
                >
                  {link.label}
                </a>
              </Fragment>
            ))}
          </li>
        ))}
      </ul>
      {hidden > 0 && (
        // Translated text inside the notes, which are English.
        <p lang={i18n.resolvedLanguage} className="text-muted-foreground mt-1.5 pl-5 text-xs">
          {t("whats_new.dialog.more_features", { count: hidden })}
        </p>
      )}
    </div>
  );
}

/** Full offline release notes dialog, shared between the System page and the What's new dialog. */
export function ReleaseNotesDialog({
  installed,
  open,
  onOpenChange,
}: {
  installed?: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const { t } = useTranslation();
  // The notes are built into the server, so they only change with a new version.
  const notes = useQuery({
    queryKey: ["release-notes"],
    queryFn: () => body(api.GET("/api/v1/release-notes")),
    enabled: open,
    staleTime: Infinity,
  });
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="sm:max-w-2xl">
        <DialogHeader>
          <DialogTitle>{t("system.release_notes.title")}</DialogTitle>
          <DialogDescription>{t("system.release_notes.description")}</DialogDescription>
        </DialogHeader>
        {notes.isPending ? (
          <Loading />
        ) : !notes.data ? (
          <Failure error={notes.error} />
        ) : (
          <div className="space-y-6">
            <NotRefreshed query={notes} modal />
            {notes.data.map((release) => (
              <section key={release.version}>
                <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
                  <h3 className="font-mono font-medium">
                    {release.url ? (
                      <a href={release.url} target="_blank" rel="noreferrer" className="underline-offset-4 hover:underline">
                        {release.version}
                      </a>
                    ) : (
                      release.version
                    )}
                  </h3>
                  {release.version === installed && <Badge variant="outline">{t("system.release_notes.installed")}</Badge>}
                  {release.date && <span className="text-muted-foreground text-xs">{date(Date.parse(release.date), true)}</span>}
                </div>
                {/* The notes come from the server in English. */}
                <div lang="en">
                  {release.sections.map((section) => (
                    <ReleaseSectionBlock key={section.title} section={section} />
                  ))}
                </div>
              </section>
            ))}
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
}

function breakingSections(release: Release) {
  return release.sections.filter((s) => s.kind === "breaking" && s.changes.length > 0);
}

/** One release in the What's new dialog; `breakingOnly` leaves out features and the fix summary. */
function ReleaseHighlights({ release, breakingOnly = false }: { release: Release; breakingOnly?: boolean }) {
  const { t } = useTranslation();
  const breaking = breakingSections(release);
  const featureSections = breakingOnly ? [] : release.sections.filter((s) => s.kind === "features" && s.changes.length > 0);
  // Merge repeated Features headings so the cap applies to the whole release, not to each heading.
  const first = featureSections[0];
  const features: ReleaseSection[] = first ? [{ ...first, changes: featureSections.flatMap((s) => s.changes) }] : [];
  const fixes = release.sections
    .filter((s) => s.kind === "fixes")
    .reduce((sum, s) => sum + s.changes.length, 0);
  const perf = release.sections
    .filter((s) => s.kind === "performance")
    .reduce((sum, s) => sum + s.changes.length, 0);

  const summary = breakingOnly
    ? null
    : fixes > 0 && perf > 0
      ? t("whats_new.dialog.also_fixes_and_perf", {
          fixes: t("whats_new.dialog.fixes", { count: fixes }),
          perf: t("whats_new.dialog.performance", { count: perf }),
        })
      : fixes > 0
        ? t("whats_new.dialog.also_single", { items: t("whats_new.dialog.fixes", { count: fixes }) })
        : perf > 0
          ? t("whats_new.dialog.also_single", { items: t("whats_new.dialog.performance", { count: perf }) })
          : null;

  return (
    <section>
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        <h3 className="font-mono font-medium">
          <a
            href={`${RELEASE_URL}${release.version}`}
            target="_blank"
            rel="noreferrer"
            className="relative inline-flex items-center gap-1 underline-offset-4 after:absolute after:-inset-x-2 after:-inset-y-1 hover:underline"
          >
            {release.version}
            <ExternalLink className="text-muted-foreground size-3" aria-hidden />
          </a>
        </h3>
        {release.date && <span className="text-muted-foreground text-xs">{date(Date.parse(release.date), true)}</span>}
      </div>
      {/* The notes come from the server in English. */}
      <div lang="en">
        {breaking.map((section) => (
          <ReleaseSectionBlock key={section.title} section={section} />
        ))}
        {features.map((section) => (
          <ReleaseSectionBlock key={section.title} section={section} max={MAX_FEATURES} />
        ))}
      </div>
      {breaking.length === 0 && features.length === 0 && (
        <p className="text-muted-foreground mt-2 text-xs">{t("whats_new.dialog.no_features")}</p>
      )}
      <p className="text-muted-foreground mt-2 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs">
        {summary && <span>{summary}</span>}
        <a
          href={`${RELEASE_URL}${release.version}`}
          target="_blank"
          rel="noreferrer"
          className="hover:text-foreground relative inline-flex items-center gap-1 underline-offset-4 after:absolute after:-inset-x-2 after:-inset-y-1 hover:underline"
        >
          {t("whats_new.dialog.github_release")}
          <ExternalLink className="size-3" aria-hidden />
        </a>
      </p>
    </section>
  );
}

function WhatsNewDialog({
  query,
  open,
  onOpenChange,
  description,
  releases,
  onAllNotes,
}: {
  /** The read that `releases` come from. */
  query: UseQueryResult<unknown>;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  description: string;
  releases: Release[];
  onAllNotes: () => void;
}) {
  const { t } = useTranslation();
  // The cap is for features only: breaking changes of every release still show.
  const visible = releases.slice(0, MAX_RELEASES);
  const hidden = releases.slice(MAX_RELEASES);
  const hiddenBreaking = hidden.filter((release) => breakingSections(release).length > 0);
  const content = useRef<HTMLDivElement>(null);
  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        ref={content}
        className="sm:max-w-2xl"
        // Radix skips links when it picks the first focus, so it would focus "All release notes" below the fold.
        // Focus the dialog itself: its title is read first, and Tab reaches the release links from the top.
        onOpenAutoFocus={(e) => {
          e.preventDefault();
          content.current?.focus();
        }}
      >
        <DialogHeader>
          <DialogTitle>{t("whats_new.dialog.title")}</DialogTitle>
          <DialogDescription>{description}</DialogDescription>
        </DialogHeader>
        <div className="space-y-6">
          <NotRefreshed query={query} modal />
          {visible.map((release) => (
            <ReleaseHighlights key={release.version} release={release} />
          ))}
          {hiddenBreaking.map((release) => (
            <ReleaseHighlights key={release.version} release={release} breakingOnly />
          ))}
          {hidden.length > 0 && (
            <p className="text-muted-foreground text-xs">
              {t("whats_new.dialog.more_releases", { count: hidden.length })}
            </p>
          )}
        </div>
        <DialogFooter>
          <Button variant="outline" onClick={onAllNotes}>
            {t("whats_new.dialog.all_notes")}
          </Button>
          <Button onClick={() => onOpenChange(false)}>{t("whats_new.dialog.done")}</Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

/** App-wide notice shown once per viewer after an upgrade that introduces new features. */
export function WhatsNew() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const [open, setOpen] = useState(false);
  const [allNotes, setAllNotes] = useState(false);

  const query = useQuery({
    queryKey: ["whats-new"],
    queryFn: () => body(api.GET("/api/v1/whats-new")),
  });

  const markSeen = useMutation({
    mutationFn: (version: string) =>
      body(api.POST("/api/v1/whats-new/seen", { body: { version } })),
    onError: (error) => toast.error(t("whats_new.notice.not_saved"), { description: error.message }),
    onSuccess: async (_res, version) => {
      // A notice fetch that started before the POST would otherwise bring the notice back.
      await client.cancelQueries({ queryKey: ["whats-new"] });
      const current = client.getQueryData<Schemas["WhatsNew"]>(["whats-new"]);
      if (current?.releases[0]?.version === version) {
        // Hide the notice now; the refetch below confirms it.
        client.setQueryData<Schemas["WhatsNew"]>(["whats-new"], (old) =>
          old ? { ...old, since: version, releases: [] } : old,
        );
      }
      // Always ask the server: a newer notice can load while the POST runs, and after a
      // logout the cached notice can belong to another viewer.
      await client.invalidateQueries({ queryKey: ["whats-new"] });
    },
  });

  const data = query.data;
  const releases = data?.releases ?? [];
  const newest = releases[0]?.version;

  const dismiss = () => {
    if (newest && !markSeen.isPending) {
      markSeen.mutate(newest);
    }
  };

  const handleDialogOpenChange = (next: boolean) => {
    setOpen(next);
    if (!next) dismiss();
  };

  const handleAllNotes = () => {
    setOpen(false);
    dismiss();
    setAllNotes(true);
  };

  const showBanner = releases.length > 0 && data !== undefined;
  const hasBreaking = releases.some((r) => r.sections.some((s) => s.kind === "breaking" && s.changes.length > 0));

  return (
    <>
      {showBanner && (
        <Alert className="mb-6">
          <Info />
          <AlertTitle>
            {releases.length === 1
              ? t("whats_new.notice.title_single", { version: data.version })
              : t("whats_new.notice.title_multiple", { version: data.version })}
          </AlertTitle>
          <AlertDescription>
            <p>
              {hasBreaking
                ? t("whats_new.notice.description_breaking")
                : t("whats_new.notice.description")}
            </p>
            <div className="mt-2 flex flex-wrap gap-2">
              <Button size="sm" variant="outline" onClick={() => setOpen(true)}>
                {t("whats_new.notice.open")}
              </Button>
              <Button size="sm" variant="ghost" disabled={markSeen.isPending} onClick={dismiss}>
                {t("whats_new.notice.dismiss")}
              </Button>
            </div>
            {markSeen.isError && (
              <p role="alert" className="text-destructive mt-2">
                {t("whats_new.notice.not_saved")} <span lang="en">{markSeen.error.message}</span>
              </p>
            )}
          </AlertDescription>
        </Alert>
      )}
      {data && (
        <WhatsNewDialog
          query={query}
          open={open}
          onOpenChange={handleDialogOpenChange}
          description={
            data.since
              ? t("whats_new.dialog.description_since", { since: data.since })
              : t("whats_new.dialog.description_version", { version: data.version })
          }
          releases={releases}
          onAllNotes={handleAllNotes}
        />
      )}
      <ReleaseNotesDialog installed={data?.version} open={allNotes} onOpenChange={setAllNotes} />
    </>
  );
}

/** Re-opens the What's new highlights for the installed release from the System page. */
export function WhatsNewReopenDialog({
  version,
  open,
  onOpenChange,
  onAllNotes,
}: {
  version: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
  onAllNotes: () => void;
}) {
  const { t } = useTranslation();
  const notes = useQuery({
    queryKey: ["release-notes"],
    queryFn: () => body(api.GET("/api/v1/release-notes")),
    enabled: open,
    staleTime: Infinity,
  });
  const release = notes.data?.find((r) => r.version === version);

  if (open && !release) {
    return (
      <Dialog open={open} onOpenChange={onOpenChange}>
        <DialogContent className="sm:max-w-2xl">
          <DialogHeader>
            <DialogTitle>{t("whats_new.dialog.title")}</DialogTitle>
            <DialogDescription>{t("whats_new.dialog.description_version", { version })}</DialogDescription>
          </DialogHeader>
          <ReadFailure query={notes} modal />
          {/* Older notes do not have a newer version, so only a good answer says that there is nothing about it. */}
          {notes.isPending ? <Loading /> : !notes.error && <p className="text-muted-foreground text-sm">{t("whats_new.dialog.no_features")}</p>}
          <DialogFooter>
            <Button variant="outline" onClick={onAllNotes}>
              {t("whats_new.dialog.all_notes")}
            </Button>
            <Button onClick={() => onOpenChange(false)}>{t("whats_new.dialog.done")}</Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    );
  }

  return (
    <WhatsNewDialog
      query={notes}
      open={open}
      onOpenChange={onOpenChange}
      description={t("whats_new.dialog.description_version", { version })}
      releases={release ? [release] : []}
      onAllNotes={onAllNotes}
    />
  );
}
