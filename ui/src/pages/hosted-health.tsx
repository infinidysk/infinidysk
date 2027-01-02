import { keepPreviousData, useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { CircleAlert, Loader2, ScanSearch } from "lucide-react";
import { type ReactNode, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Link } from "react-router";
import { toast } from "sonner";
import { api, body, type Schemas } from "../api/client";
import { type AccountHealth, accountTone, checkTones, fileStates, fileTones, inTrouble, needsSettings, serviceNames } from "../debrid";
import { ago, bytes, stamp, time } from "../format";
import { useOutdated } from "../connection";
import { useUsesTorrents } from "../debrid-accounts";
import { TO_TITLE } from "../settings";
import { cn } from "@/lib/utils";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { Fact, Failure, Loading, NotRefreshed, PAGE, Pager, pageWithin, ReadFailure, ReleaseName, Status, useReadFailed } from "../ui";

type FileHealth = Schemas["HostedFileHealth"];

// Below `debrid`, so an event about torrents refreshes them with the accounts.
const HEALTH = ["debrid", "health"];
const POLL_MS = 30_000;

function useHostedHealth(enabled = true) {
  return useQuery({
    queryKey: HEALTH,
    queryFn: () => body(api.GET("/api/v1/health/hosted")),
    enabled,
    // An install without accounts asks once.
    refetchInterval: (query) => (query.state.data?.accounts.length ? POLL_MS : false),
  });
}

/** The torrent files that need a look, by account. An account that serves nothing is one row, not one for each file. */
export function HostedFiles() {
  const { t } = useTranslation();
  const health = useHostedHealth();
  // Files of a removed account show too, but an install that uses no torrents sees neither the wait nor a failure.
  const uses = useUsesTorrents();
  const failed = useReadFailed(health);
  const old = useOutdated() || health.isError;
  if (!health.isFetched) return uses ? <Loading /> : null;
  if (!health.data?.accounts.length && !(failed && uses)) return null;
  return (
    <section aria-labelledby="hosted-files" className="mb-6">
      <h2 id="hosted-files" className="mb-1 font-medium">
        {t("hosted.title")}
      </h2>
      <p className="text-muted-foreground mb-3 text-pretty">{t("hosted.description")}</p>
      <ReadFailure query={health} className="mb-3" />
      {!!health.data?.accounts.length && (
        <ul className="space-y-3">
          {health.data.accounts.map((account) => (
            <li key={account.account} className="bg-card overflow-hidden rounded-lg border">
              <Account account={account} old={old} />
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}

function Account({ account: a, old }: { account: AccountHealth; old: boolean }) {
  const { t } = useTranslation();
  const service = serviceNames[a.service];
  return (
    <>
      <div className="flex flex-wrap items-start justify-between gap-x-3 gap-y-2 px-3 py-2.5">
        <div className="min-w-0 flex-1 basis-64 space-y-1">
          <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
            <Status tone={old ? "muted" : accountTone(a)} className="min-w-0">
              <span className="min-w-0 truncate font-medium">{a.name ?? t("explorer.hosted.account_removed")}</span>
            </Status>
            {a.name !== service && <Badge variant="secondary">{service}</Badge>}
          </div>
          {/* The server's sentence says why, and what comes next. */}
          <p lang="en" className="break-words">
            {a.summary}
          </p>
          <p className="text-muted-foreground text-xs tabular-nums">
            {t("debrid.files", { count: a.files.total })}
            {a.listed_at != null && <span title={stamp(a.listed_at)}> · {t("hosted.listed", { time: ago(a.listed_at) })}</span>}
            {a.failed != null && a.retry_at != null && <span title={stamp(a.retry_at)}> · {t("debrid.next_try", { time: ago(a.retry_at) })}</span>}
            {a.overdue > 0 && <span className="text-warning-text"> · {t("hosted.overdue", { count: a.overdue })}</span>}
          </p>
        </div>
        {needsSettings(a.action) && (
          <Button variant="outline" size="sm" asChild>
            <Link to="/settings/debrid" state={TO_TITLE}>
              {t("torrent_clients.account_link")}
            </Link>
          </Button>
        )}
      </div>
      {a.serves && inTrouble(a.files) > 0 && <Files account={a.account} />}
    </>
  );
}

/** The files of one account that are lost, failing or in doubt, the worst first. */
function Files({ account }: { account: string }) {
  const { t } = useTranslation();
  const [offset, setOffset] = useState(0);
  const query = { account, limit: PAGE, offset };
  const list = useQuery({
    queryKey: ["debrid", "files", query],
    queryFn: () => body(api.GET("/api/v1/health/hosted/files", { params: { query } })),
    refetchInterval: POLL_MS,
    placeholderData: keepPreviousData,
  });
  const failed = useReadFailed(list);
  const total = list.data?.total ?? 0;
  const settled = !!list.data && !list.isFetching;
  // Files that work again leave the list; once a page empties, show the one before it.
  useEffect(() => {
    if (settled) setOffset((current) => pageWithin(current, total));
  }, [settled, total]);
  if (!list.data) return list.isError ? <Failure error={list.error} className="mx-3 mb-3" /> : <Loading />;
  if (total === 0) return failed ? <NotRefreshed query={list} className="border-t p-3" /> : null;
  return (
    <div className="border-t">
      <NotRefreshed query={list} className="p-3" />
      {/* Its text starts where that of the account above it does. */}
      <Table className={cn("[&_tr>*:first-child]:pl-3 [&_tr>*:last-child]:pr-3", list.isPlaceholderData && "opacity-80")}>
        <TableHeader>
          <TableRow>
            <TableHead>{t("health.column.item")}</TableHead>
            <TableHead className="hidden w-36 sm:table-cell">{t("health.schedule.state")}</TableHead>
            <TableHead className="hidden w-24 text-right sm:table-cell">{t("queue.column.size")}</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {list.data.files.map((file) => (
            <TableRow key={file.item_id}>
              <TableCell className="w-full max-w-0">
                <Link
                  to={`/explorer?${new URLSearchParams({ item: file.item_id, search: file.name })}`}
                  className="block truncate hover:underline"
                  title={file.path}
                >
                  <ReleaseName name={file.name} />
                </Link>
                {file.category && <div className="text-muted-foreground truncate text-xs">{file.category}</div>}
                <div className="mt-0.5 sm:hidden">
                  <FileState health={file.health} compact />
                </div>
                <div className="mt-0.5 space-y-1 text-xs whitespace-normal">
                  <p lang="en" className="text-muted-foreground break-words">
                    {file.health.summary}
                  </p>
                  <NextStep id={file.item_id} health={file.health} listed />
                </div>
              </TableCell>
              <TableCell className="hidden align-top sm:table-cell">
                <FileState health={file.health} compact />
              </TableCell>
              <TableCell className="hidden text-right align-top tabular-nums sm:table-cell">{bytes(file.size_bytes)}</TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
      {(offset > 0 || total > PAGE) && (
        <div className="px-3 pb-3">
          <Pager offset={offset} more={offset + PAGE < total} onChange={setOffset} />
        </div>
      )}
    </div>
  );
}

function FileState({ health, compact }: { health: Pick<FileHealth, "state">; compact?: boolean }) {
  const { t } = useTranslation();
  return (
    <Status tone={fileTones[health.state]} compact={compact}>
      {t(fileStates[health.state])}
    </Status>
  );
}

/** The one thing to do about a file, or when infinidysk looks again by itself. `listed`: in a list, not in the opened file. */
function NextStep({ id, health, listed }: { id: string; health: FileHealth; listed?: boolean }) {
  const { t } = useTranslation();
  if (health.action === "check_access") return <CheckAccess id={id} health={health} listed={listed} />;
  if (health.action === "review_in_arr") return <p>{t("hosted.next.review_in_arr")}</p>;
  if (health.action === "review") return <p>{listed ? t("hosted.next.review") : t("hosted.next.review_here")}</p>;
  if (health.action === "wait" && health.next_check_at != null)
    return (
      <p className="text-muted-foreground" title={stamp(health.next_check_at)}>
        {t("hosted.next.check", { time: ago(health.next_check_at) })}
      </p>
    );
  return null;
}

/**
 * Asks the service about a file, reads a little of it and shows the answer, until the state of the file is another one.
 * A `listed` file leaves the list with a good answer, so that one is a toast too.
 */
function CheckAccess({ id, health, listed, children }: { id: string; health: FileHealth; listed?: boolean; children?: ReactNode }) {
  const { t } = useTranslation();
  const client = useQueryClient();
  const check = useMutation({
    mutationFn: () => body(api.POST("/api/v1/files/{id}/check-access", { params: { path: { id } } })),
    // What the page said before tells whether the check changed anything.
    onMutate: () => health.summary,
    onSuccess: (report) => {
      client.setQueryData(["debrid", "file", id], report.health);
      if (listed && report.result === "works") toast.success(<span lang="en">{report.message}</span>);
    },
    // Also after a failure, which can have changed what is known.
    onSettled: () => {
      void client.invalidateQueries({ queryKey: ["debrid"] });
      void client.invalidateQueries({ queryKey: ["file", id] });
      void client.invalidateQueries({ queryKey: ["files"] });
    },
  });
  const report = check.data?.health.state === health.state ? check.data : undefined;
  const at = { time: time(check.submittedAt) };
  return (
    <div className="space-y-1.5 pt-1">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        <Button type="button" variant="outline" size="xs" className="max-sm:h-9" disabled={check.isPending} onClick={() => check.mutate()}>
          {check.isPending ? <Loader2 className="animate-spin" /> : <ScanSearch />}
          {t("hosted.check.button")}
        </Button>
        {/* Always mounted, so screen readers announce what appears in it. */}
        <span role="status" className="text-xs">
          {check.isPending ? (
            <span className="text-muted-foreground">{t("hosted.check.running")}</span>
          ) : (
            report &&
            (report.message !== health.summary ? (
              <Status tone={checkTones[report.result]} wrap>
                <span lang="en">{report.message}</span>
              </Status>
            ) : (
              // The answer is on the page already, as the state of the file.
              <span className="text-muted-foreground">
                {check.context === report.message ? t("hosted.check.unchanged", at) : t("hosted.check.done_at", at)}
              </span>
            ))
          )}
        </span>
      </div>
      {check.isError && (
        <p role="alert" lang="en" className="text-destructive flex items-start gap-2 text-xs break-words">
          <CircleAlert className="mt-px size-3.5 shrink-0" />
          {check.error.message}
        </p>
      )}
      {children}
    </div>
  );
}

/** What is known about one torrent file, and Check access. `down` leaves out what its account already says. */
export function HostedFileHealth({ id, down }: { id: string; down: boolean }) {
  const { t } = useTranslation();
  const file = useQuery({
    queryKey: ["debrid", "file", id],
    queryFn: () => body(api.GET("/api/v1/files/{id}/hosted", { params: { path: { id } } })),
    refetchInterval: POLL_MS,
  });
  const limits = useHostedHealth(!down).data?.check_access;
  const health = file.data;
  if (!health) return <ReadFailure query={file} />;
  const seen = Math.max(health.listed_at ?? 0, health.checked_at ?? 0, health.proved_at ?? 0);
  return (
    <section aria-label={t("explorer.details.health")} className="space-y-3 rounded-lg border p-3">
      <NotRefreshed query={file} />
      {!down && (
        <div className="space-y-1.5">
          <FileState health={health} />
          <p lang="en" className="text-muted-foreground break-words">
            {health.summary}
          </p>
          {health.action !== "check_access" && <NextStep id={id} health={health} />}
          <CheckAccess id={id} health={health}>
            <p className="text-muted-foreground text-xs text-pretty">
              {limits && health.service
                ? t("hosted.check.cost", { service: serviceNames[health.service], size: bytes(limits.max_bytes) })
                : t("hosted.check.cost_unknown")}
            </p>
          </CheckAccess>
        </div>
      )}
      <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1.5 text-xs">
        <Fact label={t("hosted.fact.seen")} title={seen > 0 ? stamp(seen) : undefined}>
          {seen > 0 ? ago(seen) : "–"}
        </Fact>
        {health.read_ok_at != null && (
          <Fact label={t("hosted.fact.read")} title={stamp(health.read_ok_at)}>
            {ago(health.read_ok_at)}
          </Fact>
        )}
        {health.missed_at != null && (
          <Fact label={t("hosted.fact.missed")} title={stamp(health.missed_at)}>
            {ago(health.missed_at)}
          </Fact>
        )}
        {health.fault && (
          <Fact label={t("hosted.fact.failed")} title={stamp(health.fault.last_at)}>
            {health.fault.left_bytes != null
              ? t("hosted.fact.failed_left", { time: ago(health.fault.last_at), size: bytes(health.fault.left_bytes) })
              : ago(health.fault.last_at)}
          </Fact>
        )}
      </dl>
    </section>
  );
}
