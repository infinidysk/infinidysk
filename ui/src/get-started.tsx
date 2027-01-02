import { useQuery } from "@tanstack/react-query";
import { Check, X } from "lucide-react";
import { type ReactNode, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { Link } from "react-router";
import { cn } from "@/lib/utils";
import { Button } from "@/components/ui/button";
import { api, body } from "./api/client";
import { useDebridOnly } from "./debrid-accounts";
import type { MessageKey } from "./i18n";
import { useLive } from "./live-sample";
import { useSettings } from "./settings";
import { IconButton, inlineLink } from "./ui";

const DISMISSED = "infinidysk.dismissed-get-started";

const STEPS = ["provider", "client", "arr", "mount", "import"] as const;
type Step = (typeof STEPS)[number];

const links: Record<Step, string> = {
  provider: "/settings/providers",
  client: "/settings/download-client",
  arr: "/settings/arr",
  mount: "/settings/mount",
  import: "/queue",
};
const titles: Record<Step, MessageKey> = {
  provider: "get_started.provider.title",
  client: "get_started.client.title",
  arr: "get_started.arr.title",
  mount: "get_started.mount.title",
  import: "get_started.import.title",
};
const reasons: Record<Step, MessageKey> = {
  provider: "get_started.provider.why",
  client: "get_started.client.why",
  arr: "get_started.arr.why",
  mount: "get_started.mount.why",
  import: "get_started.import.why",
};
const actions: Record<Step, MessageKey> = {
  provider: "get_started.provider.action",
  client: "get_started.client.action",
  arr: "get_started.arr.action",
  mount: "get_started.mount.action",
  import: "get_started.import.action",
};

/** The same for someone whose files all come from a debrid account. */
const torrentLinks: Record<Step, string> = { ...links, provider: "/settings/debrid", import: "/queue/torrents" };
const torrentReasons: Record<Step, MessageKey> = {
  provider: "get_started.provider.why",
  client: "get_started.client.why_torrents",
  arr: "get_started.arr.why_torrents",
  mount: "get_started.mount.why",
  import: "get_started.import.why_torrents",
};
const torrentActions: Record<Step, MessageKey> = {
  provider: "get_started.provider.action",
  client: "get_started.client.action_torrents",
  arr: "get_started.arr.action",
  mount: "get_started.mount.action",
  import: "get_started.import.action",
};

/**
 * On Overview until the first import: the steps from an empty install to a file that plays, in the order of the install
 * guide. `empty` says that the library has no file and never had one. Until that and every tick is known, nothing shows:
 * a check that failed is no open step. The ticks come from what Overview keeps up to date anyway, so a step done
 * elsewhere is soon done here too. The live sample and the Arr status leave out what is switched off.
 */
export function GetStarted({ empty }: { empty: boolean }) {
  const { t } = useTranslation();
  const [dismissed, setDismissed] = useState(() => localStorage.getItem(DISMISSED) === "true");
  const providers = useLive().data?.providers;
  const mount = useQuery({ queryKey: ["status"], queryFn: () => body(api.GET("/api/v1/status")) }).data?.mount;
  const arrs = useQuery({ queryKey: ["arr-status"], queryFn: () => body(api.GET("/api/v1/arr/status")), refetchInterval: 30_000 }).data?.instances;
  const accounts = useSettings().data?.settings.debrid.accounts;
  const debridOnly = useDebridOnly();
  if (!empty || dismissed || !providers || !mount || !arrs || !accounts) return null;
  const names = (list: { name: string }[]) => (list.length > 0 ? list.map((entry) => entry.name).join(", ") : undefined);
  /** What shows that a step is done. Without the built-in mount there is no step for it. */
  const done: Partial<Record<Step, ReactNode>> = {
    provider: names([...providers, ...accounts.filter((account) => account.enabled)]),
    // An Arr that is added here reports its download clients. Only a verified SABnzbd client, or a torrent client that
    // signed in with one of our logins, is this installation.
    client: names(arrs.filter((arr) => arr.clients.some((client) => client.binding === "verified") || arr.torrent_clients.some((client) => client.login))),
    arr: names(arrs),
    mount: mount.mounted && <span className="font-mono break-all">{mount.dir}</span>,
  };
  // These may have the client already: an Arr that did not answer, and one that hides the client's key and cannot test it.
  const unconfirmed = names(
    arrs.filter((arr) => arr.error != null || arr.checked_at_ms == null || arr.clients.some((client) => client.binding === "unverified")),
  );
  /** Below the reason of an open step: when infinidysk sees that it is done, or why it cannot tell. */
  const notes: Partial<Record<Step, ReactNode>> = {
    provider: <Trans i18nKey="get_started.provider.debrid" components={{ debrid: <Link to="/settings/debrid" className={inlineLink} /> }} />,
    client:
      arrs.length === 0
        ? t("get_started.client.later")
        : unconfirmed && (
            <Trans i18nKey="get_started.client.unconfirmed" values={{ names: unconfirmed }} components={{ arrs: <Link to={links.arr} className={inlineLink} /> }} />
          ),
  };
  const list = STEPS.filter((id) => id !== "mount" || mount.enabled);
  const next = list.find((id) => !done[id]);
  return (
    <section aria-labelledby="get-started" className="bg-card mb-6 overflow-hidden rounded-lg border">
      <div className="flex items-center gap-3 border-b py-2 pr-2 pl-4">
        <h2 id="get-started" className="mr-auto font-medium">
          {t("get_started.title")}
        </h2>
        <span className="text-muted-foreground text-xs tabular-nums">
          {t("get_started.done", { done: list.filter((id) => done[id]).length, total: list.length })}
        </span>
        <IconButton
          label={t("get_started.dismiss")}
          onClick={() => {
            localStorage.setItem(DISMISSED, "true");
            setDismissed(true);
            document.getElementById("main")?.focus({ preventScroll: true });
          }}
        >
          <X />
        </IconButton>
      </div>
      <ol className="divide-y">
        {list.map((id, i) => (
          <li key={id} className="flex flex-wrap items-center gap-x-3 gap-y-2 px-4 py-3">
            <span
              className={cn(
                "grid size-5 shrink-0 place-items-center rounded-full border text-xs tabular-nums",
                done[id] ? "border-success text-success" : id === next ? "border-primary text-primary" : "text-muted-foreground",
              )}
            >
              {done[id] ? <Check className="size-3" aria-hidden /> : <span aria-hidden>{i + 1}</span>}
              {done[id] && <span className="sr-only">{t("get_started.step_done")}</span>}
            </span>
            <div className="min-w-0 flex-1 basis-56 wrap-anywhere">
              <p className="font-medium">{id === "provider" && debridOnly ? t("get_started.provider.title_debrid") : t(titles[id])}</p>
              <p className="text-muted-foreground text-xs">{done[id] || (debridOnly ? t(torrentReasons[id]) : t(reasons[id]))}</p>
              {!done[id] && notes[id] && <p className="text-muted-foreground text-xs">{notes[id]}</p>}
            </div>
            {!done[id] && (
              // Only the next step has the filled button: one primary action at a time.
              <Button size="sm" variant={id === next ? "default" : "outline"} asChild>
                <Link to={(debridOnly ? torrentLinks : links)[id]}>{debridOnly ? t(torrentActions[id]) : t(actions[id])}</Link>
              </Button>
            )}
          </li>
        ))}
      </ol>
    </section>
  );
}
