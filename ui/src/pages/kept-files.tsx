import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { TFunction } from "i18next";
import { Info } from "lucide-react";
import { useTranslation } from "react-i18next";
import { Link } from "react-router";
import { toast } from "sonner";
import { api, body, type Schemas } from "../api/client";
import { useUsesTorrents } from "../debrid-accounts";
import { ago, stamp } from "../format";
import type { MessageKey } from "../i18n";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { ConfirmButton, Failure, Panel, ReleaseName } from "../ui";

type Kept = Schemas["KeptFile"];

// Below `torrents`: only a torrent can replace a file before it is proved, and its events refresh this too.
const KEPT = ["torrents", "kept"];
/** Files the Health page names. The rest are only counted. */
const SHOWN = 100;

const why: Record<Schemas["HoldReason"], MessageKey> = {
  upgrade: "kept.why.upgrade",
  missing: "kept.why.missing",
  repair: "kept.why.repair",
};

const whyKept = (t: TFunction, file: Kept) =>
  file.arr_name != null ? t(why[file.reason], { arr: file.arr_name, time: ago(file.since) }) : t("kept.arr_gone", { time: ago(file.since) });

/**
 * Whether an Arr waits here for a replacement of the file, since when, and the way to end that. It does what the Arr's
 * delete would have done: a Usenet file that no Arr has goes at once, a `torrent` file is left to the cleanup.
 */
export function KeptFile({ id, torrent }: { id: string; torrent: boolean }) {
  const { t } = useTranslation();
  // Asked for without an account and a login too: a file can outlive both. Only a failure is no concern then.
  const uses = useUsesTorrents();
  const client = useQueryClient();
  const kept = useQuery({
    queryKey: [...KEPT, "item", id],
    queryFn: () => body(api.GET("/api/v1/health/kept", { params: { query: { item: id } } })),
  });
  const end = useMutation({
    mutationFn: (hold: string) => body(api.DELETE("/api/v1/health/kept/{id}", { params: { path: { id: hold } } })),
    onSuccess: () => toast.success(t("kept.ended")),
    onSettled: () => {
      void client.invalidateQueries({ queryKey: KEPT });
      // The file itself can be gone, and then its details close.
      void client.invalidateQueries({ queryKey: ["file", id] });
      void client.invalidateQueries({ queryKey: ["files"] });
    },
  });
  return (
    <>
      {kept.isError && (uses || !!kept.data?.total) && <Failure error={kept.error} />}
      {kept.data?.files.map((file) => (
        <Alert key={file.id}>
          <Info />
          <AlertTitle>{t("kept.title")}</AlertTitle>
          <AlertDescription>
            <p title={stamp(file.since)}>{whyKept(t, file)}</p>
            {file.note && <p lang="en">{file.note}</p>}
            <p>{t("kept.until")}</p>
            <div className="mt-2">
              <ConfirmButton
                variant="outline"
                disabled={end.isPending}
                label={t("kept.end")}
                title={t("kept.end_title")}
                message={torrent ? t("kept.end_torrent") : t("kept.end_usenet")}
                confirm={t("kept.end")}
                confirmVariant={torrent ? "default" : "destructive"}
                onConfirm={() => end.mutate(file.id)}
              />
            </div>
          </AlertDescription>
        </Alert>
      ))}
      {end.isError && <Failure error={end.error} />}
    </>
  );
}

/** The files that have waited for more than a day. Nothing ends that by itself, so a person has to look. */
export function KeptFiles() {
  const { t } = useTranslation();
  const uses = useUsesTorrents();
  const query = { overdue: true, limit: SHOWN };
  const kept = useQuery({
    queryKey: [...KEPT, "overdue"],
    queryFn: () => body(api.GET("/api/v1/health/kept", { params: { query } })),
  });
  const failure = kept.isError && (uses || !!kept.data?.total) && <Failure error={kept.error} className="mb-6" />;
  if (!kept.data?.total) return failure || null;
  const { files, total } = kept.data;
  // The same for every file it is about, so it is said once.
  const notes = new Set(files.flatMap((file) => file.note ?? []));
  return (
    <>
      {failure}
      <Panel className="mb-6">
        <div className="border-b px-4 py-3">
          <h2 className="font-medium">{t("kept.overdue", { count: total })}</h2>
          <p className="text-muted-foreground text-xs text-pretty">{t("kept.overdue_about")}</p>
          {[...notes].map((note) => (
            <p key={note} lang="en" className="mt-1 text-xs text-pretty">
              {note}
            </p>
          ))}
        </div>
        {/* Reachable by keyboard: a list that scrolls needs something in it that takes focus, and each row is a link. */}
        <ul className="max-h-64 divide-y overflow-y-auto px-4 text-xs">
          {files.map((file) => (
            <li key={file.id} className="flex flex-wrap items-baseline gap-x-3">
              <Link to={`/explorer?${new URLSearchParams({ item: file.item_id, search: file.name })}`} className="min-w-0 truncate py-2 hover:underline max-sm:pt-3" title={file.path}>
                <ReleaseName name={file.name} />
              </Link>
              <span className="text-muted-foreground max-sm:pb-3" title={stamp(file.since)}>
                {whyKept(t, file)}
              </span>
            </li>
          ))}
          {total > files.length && <li className="text-muted-foreground py-2">{t("kept.more", { count: total - files.length })}</li>}
        </ul>
      </Panel>
    </>
  );
}
