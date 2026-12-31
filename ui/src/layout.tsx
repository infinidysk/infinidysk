import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Component, type ReactNode, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { Link, Outlet, useLocation } from "react-router";
import { toast } from "sonner";
import {
  Activity,
  ChartColumn,
  CircleAlert,
  CircleArrowUp,
  ChevronsUpDown,
  FolderTree,
  Gauge,
  HardDrive,
  Languages,
  ListOrdered,
  type LucideIcon,
  LogOut,
  Menu,
  Monitor,
  Moon,
  RefreshCw,
  Settings,
  Sun,
  Terminal,
  User,
  X,
} from "lucide-react";
import { cn } from "@/lib/utils";
import { Alert, AlertDescription, AlertTitle } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuRadioGroup,
  DropdownMenuRadioItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { api, body, HttpError } from "./api/client";
import { authKey, useAuth, Wordmark } from "./auth";
import { connection, PROBE_REQUEST_MS, TICK_MS, useConnection, whenBack } from "./connection";
import { ConnectionNotice, Reconnecting, SlowRefresh } from "./connection-notice";
import { troubledFiles } from "./debrid";
import { useActiveTorrents, useDebridAccounts, useDebridOnly } from "./debrid-accounts";
import { buildChannel, num, rate } from "./format";
import { browserLanguage, languages, type MessageKey, setLanguage, storedLanguage } from "./i18n";
import { LibraryBanner } from "./library";
import { type Live, showAnswer, showStreamed, useLive } from "./live-sample";
import { WhatsNew } from "./whats-new";
import { liveRefresh, reloadFailed } from "./live";
import { MaintenanceNow } from "./maintenance";
import { setTheme, type Theme, useTheme } from "./theme";
import { Loading } from "./ui";

const pages: { to: string; label: MessageKey; icon: LucideIcon }[] = [
  { to: "/overview", label: "layout.nav.overview", icon: Gauge },
  { to: "/queue", label: "layout.nav.queue", icon: ListOrdered },
  { to: "/explorer", label: "layout.nav.explorer", icon: FolderTree },
  { to: "/health", label: "layout.nav.health", icon: Activity },
  { to: "/stats", label: "layout.nav.stats", icon: ChartColumn },
  { to: "/system", label: "layout.nav.system", icon: Terminal },
  { to: "/settings", label: "layout.nav.settings", icon: Settings },
];

/** Refetches whatever the server says changed, and knows when it stops saying anything. Returns "try now". */
function useLiveUpdates() {
  const client = useQueryClient();
  const again = useRef(async () => {});
  useEffect(() => {
    let source: EventSource;
    let retry: number | undefined;
    // Set by any stream error, so the next open may be a server on a new version, even
    // when the first connection attempt failed.
    let dropped = false;
    const refresh = liveRefresh(client);
    const connect = () => {
      source = new EventSource("/api/v1/events");
      for (const name of ["queue", "history", "health", "torrents", "resync"]) {
        source.addEventListener(name, () => refresh.change(name));
      }
      source.addEventListener("live", (e) => {
        if (showStreamed(client, JSON.parse((e as MessageEvent<string>).data) as Live)) connection.heard();
      });
      source.onopen = () => {
        // Reconnecting usually means the server restarted, perhaps on a new version.
        void client.invalidateQueries({ queryKey: ["status"] });
        // A new version may bring a What's new notice and new release notes. Reconnect
        // marks cover lists only.
        if (dropped) {
          void client.invalidateQueries({ queryKey: ["whats-new"] });
          void client.invalidateQueries({ queryKey: ["release-notes"] });
          reloadFailed(client);
        }
        dropped = false;
        refresh.opened();
      };
      source.onerror = () => {
        dropped = true;
        // The browser retries dropped streams itself, but gives up on HTTP errors.
        if (source.readyState !== EventSource.CLOSED) return;
        void client.invalidateQueries({ queryKey: authKey });
        retry = window.setTimeout(connect, 5000);
      };
    };
    // Without samples only a request can tell a server that is gone from a proxy that holds the stream back. The
    // stream also says which lists changed, so while it is silent each answer refreshes them.
    const probe = async () => {
      try {
        const sample = await body(api.GET("/api/v1/live", { signal: AbortSignal.timeout(PROBE_REQUEST_MS) }));
        return () => {
          showAnswer(client, sample);
          refresh.change("reconnect");
          reloadFailed(client);
        };
      } catch (error) {
        if (error instanceof HttpError && error.status === 401) void client.invalidateQueries({ queryKey: authKey });
        throw error;
      }
    };
    connect();
    // The clock starts here, not when the tab opened: nothing was sent before the sign-in.
    connection.heard();
    // The stream can be back before a request is, and it may never have broken.
    const stop = whenBack(connection, () => reloadFailed(client));
    const ticker = window.setInterval(() => connection.tick(probe), TICK_MS);
    again.current = () => {
      source.close();
      window.clearTimeout(retry);
      connect();
      return connection.ask(probe);
    };
    return () => {
      stop();
      window.clearInterval(ticker);
      source.close();
      window.clearTimeout(retry);
      refresh.dispose();
      // Nobody judges the age of samples any more. A screen outside the shell, such as the switch to PostgreSQL, asks
      // the server itself, so nothing on it counts as old.
      connection.heard();
    };
  }, [client]);
  return useCallback(() => again.current(), []);
}

/** The fingerprinted entry script this tab loaded; it changes with every UI build. */
const running = document.querySelector('script[type="module"][src^="/assets/index-"][src$=".js"]')?.getAttribute("src") ?? null;

/** The build this tab last reloaded to reach, so a reload that lands on the old page again is not repeated. */
const RELOADED_FOR = "infinidysk.reloaded-for";

/** The UI build the server serves when it differs from this tab's, and whether reloading already failed to load it. */
function useNewBuild() {
  const served = useQuery({
    queryKey: ["status"],
    queryFn: () => body(api.GET("/api/v1/status")),
    // The dev server serves source, not builds.
    enabled: !import.meta.env.DEV,
    refetchInterval: 5 * 60_000,
    refetchOnWindowFocus: true,
  }).data?.ui_entry;
  if (served == null || running == null || served === running) {
    if (served != null) sessionStorage.removeItem(RELOADED_FOR);
    return { stale: false, stuck: false };
  }
  return { stale: true, stuck: sessionStorage.getItem(RELOADED_FOR) === served, served };
}

/**
 * Moves the tab to a new UI build: at once while hidden, else on the next navigation.
 * Shows `children` only while the tab runs the build the server serves.
 */
export function NewBuild({ children }: { children?: ReactNode }) {
  const { t } = useTranslation();
  const { stale, stuck, served } = useNewBuild();
  const location = useLocation();
  const seen = useRef(location.key);
  const auto = stale && !stuck;
  useEffect(() => {
    const moved = seen.current !== location.key;
    seen.current = location.key;
    if (!auto || !served) return;
    const reload = () => {
      sessionStorage.setItem(RELOADED_FOR, served);
      window.location.reload();
    };
    if (document.hidden || moved) reload();
    const hide = () => document.hidden && reload();
    document.addEventListener("visibilitychange", hide);
    return () => document.removeEventListener("visibilitychange", hide);
  }, [auto, served, location.key]);
  if (!stale) return children;
  return (
    <Alert className="mb-6">
      <CircleArrowUp />
      <AlertTitle>{t("layout.new_build.title")}</AlertTitle>
      <AlertDescription>
        <p>{stuck ? t("layout.new_build.stuck") : t("layout.new_build.pending")}</p>
        <Button size="sm" variant="outline" onClick={() => window.location.reload()}>
          <RefreshCw /> {t("layout.new_build.reload")}
        </Button>
      </AlertDescription>
    </Alert>
  );
}

function Brand() {
  return (
    <div className="flex items-center gap-2 font-medium">
      <img src="/logo.svg" alt="" className="size-6" />
      <Wordmark />
    </div>
  );
}

function Version() {
  const { t } = useTranslation();
  const query = useQuery({ queryKey: ["status"], queryFn: () => body(api.GET("/api/v1/status")) });
  const status = query.data;
  if (query.isPending) return <div className="h-12.5" />;
  if (!status) return null;
  // An unreleased build (edge, nightly) has changes past `version`, so it shows its own name.
  const label = status.build ?? status.version;
  const channel = status.build ? buildChannel(status.build) : undefined;
  const commit = status.commit?.slice(0, 7);
  const detail = !status.build
    ? label
    : commit
      ? t("layout.version.built_after_commit", { build: status.build, version: status.version, commit })
      : t("layout.version.built_after", { build: status.build, version: status.version });
  // No `aria-label`: the name is the text the link shows, so the two cannot differ in any language (WCAG 2.5.3).
  return (
    <Link
      to="/system"
      className={cn(
        "hover:bg-sidebar-accent/60 flex items-center gap-2.5 rounded-md border px-2 py-1.5",
        // A contrast theme shows a transparent border, so there it takes the color of the background.
        status.update ? "border-warning-text" : "border-transparent forced-colors:border-[Canvas]",
      )}
    >
      <HardDrive className="text-muted-foreground size-4 shrink-0" />
      <span className="min-w-0 flex-1">
        <span className="flex items-center gap-1.5 text-xs font-medium">
          {/* The product name is the same in every language. i18next-instrument-ignore-next-line */}
          <span>infinidysk</span>
          {channel && <Badge variant="outline">{channel}</Badge>}
        </span>
        <span className="text-muted-foreground block truncate font-mono text-xs" title={detail}>
          {label}
        </span>
        {status.update && (
          <span className="text-warning-text flex items-center gap-1 text-xs font-medium">
            <CircleArrowUp className="size-3.5 shrink-0" />
            {t("layout.version.update_available")}
          </span>
        )}
      </span>
      {/* Where the link goes, for a screen reader: the visible text names only the version. */}
      <span className="sr-only">{t("layout.nav.system")}</span>
    </Link>
  );
}

function Now() {
  const { t } = useTranslation();
  // Kept fresh by the `live` server-sent event.
  const query = useLive();
  const live = query.data;
  const debridOnly = useDebridOnly();
  const { state, at } = useConnection();
  if (state === "stale" || state === "lost") return <Reconnecting at={at} />;
  if (query.isPending) return <div className="h-11.5" />;
  if (!live) return null;
  const busy = live.providers.reduce((n, p) => n + p.active, 0);
  const max = live.providers.reduce((n, p) => n + p.max_connections, 0);
  // `live` and `active` are sampled separately and can briefly disagree.
  const warm = live.providers.reduce((n, p) => n + Math.max(0, p.live - p.active), 0);
  const reads = live.reads.length;
  return (
    <>
      {live.maintenance && <MaintenanceNow live={live.maintenance} />}
      {/* A value that does not fit beside its label moves under it whole, so no phrase breaks. */}
      <Link to="/overview" className="hover:bg-sidebar-accent/60 block space-y-0.5 rounded-md px-2 py-1.5 text-xs">
        <span className="flex flex-wrap items-baseline gap-x-2">
          <span className="text-muted-foreground flex items-center gap-1.5 whitespace-nowrap">
            <span data-slot="status-dot" className={cn("size-2 shrink-0 rounded-full", reads > 0 ? "bg-success" : "bg-muted-foreground/50")} />
            {t("layout.now.files_open", { count: reads })}
          </span>
          <span className="ml-auto whitespace-nowrap tabular-nums">{rate(live.read_bps)}</span>
        </span>
        {/* Usenet connections: a debrid-only install has none to count. */}
        {!debridOnly && (
          <span className="flex flex-wrap items-baseline gap-x-2">
            <span className="text-muted-foreground pl-3 whitespace-nowrap">{t("layout.now.connections")}</span>
            <span className="ml-auto whitespace-nowrap tabular-nums">
              {num(busy)} / {num(max)}
              {warm > 0 && <span className="text-muted-foreground"> · {t("layout.now.warm", { count: warm })}</span>}
            </span>
          </span>
        )}
      </Link>
      {state === "polling" && <SlowRefresh />}
    </>
  );
}

/** In the top bar, where the live status is behind the menu button. */
function TopBarConnection() {
  const { state, at } = useConnection();
  return state === "stale" || state === "lost" ? <Reconnecting at={at} compact /> : null;
}

function Account() {
  const { t, i18n } = useTranslation();
  const client = useQueryClient();
  const auth = useAuth();
  const user = auth.data?.user;
  // Without a user, this client needs no sign-in: either sign-in is off, or `local` mode exempts this network.
  // The auth status does not say which, so the label reads the saved mode.
  const mode = useQuery({
    queryKey: ["settings"],
    queryFn: () => body(api.GET("/api/v1/settings")),
    enabled: auth.data !== undefined && user == null,
  }).data?.settings.auth.mode;
  const name =
    user ??
    (mode === "disabled"
      ? t("layout.account.auth_off")
      : mode === "local"
        ? t("layout.account.local_no_sign_in")
        : t("layout.account.no_sign_in"));
  const menuName = user
    ? t("layout.account.menu", { name: user })
    : mode === "disabled"
      ? t("layout.account.menu_auth_off")
      : mode === "local"
        ? t("layout.account.menu_local_no_sign_in")
        : t("layout.account.menu_no_sign_in");
  // A language name is not a message: each language is named in its own language. While the UI follows the browser,
  // name the language shown: a catalog that failed to load leaves English.
  const browserTag = storedLanguage() ? browserLanguage() : (i18n.resolvedLanguage ?? "en");
  const browserLanguageName = languages.find((l) => l.tag === browserTag)?.name ?? "English";
  const theme = useTheme();
  const logout = useMutation({
    mutationFn: () => body(api.POST("/api/v1/auth/logout")),
    onSuccess: async () => {
      // Not a refresh: that keeps the old answer when it fails, and with it the app on screen.
      await client.resetQueries({ queryKey: authKey });
      client.removeQueries({ type: "inactive" });
    },
    onError: (error) => toast.error(t("layout.account.sign_out_failed"), { description: error.message }),
  });
  return (
    // Not modal: a modal menu marks the rest of the page `aria-hidden` while its links stay focusable (axe
    // `aria-hidden-focus`). Escape and a click outside still close it, and focus returns to the button.
    <DropdownMenu modal={false}>
      <DropdownMenuTrigger asChild>
        <button
          type="button"
          // The visible name alone ("Authentication off") does not say the theme and language are in here.
          // A user name is not a message, so it may go into one; each sign-in state gets a whole message.
          aria-label={menuName}
          className="hover:bg-sidebar-accent/60 aria-expanded:bg-sidebar-accent/60 flex h-8 w-full items-center gap-2 rounded-md px-2 font-medium transition-colors"
        >
          {/* The initial is drawn by CSS, so it is no text of the button: the name must hold the visible text
              (WCAG 2.5.3), and "A admin" is not in "admin, theme and language". */}
          <span
            aria-hidden
            data-initial={user?.[0]}
            className={cn(
              "grid size-5 shrink-0 place-items-center rounded-full text-[0.65rem] font-medium uppercase",
              user ? "bg-primary/15 text-primary before:content-[attr(data-initial)]" : "bg-foreground/10 text-muted-foreground",
            )}
          >
            {!user && <User className="size-3.5" />}
          </span>
          <span className="truncate">{name}</span>
          <ChevronsUpDown aria-hidden className="text-muted-foreground ml-auto size-4 shrink-0" />
        </button>
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" side="top" className="w-60">
        <DropdownMenuLabel>{t("layout.theme.label")}</DropdownMenuLabel>
        <DropdownMenuRadioGroup value={theme} onValueChange={(value) => setTheme(value as Theme)}>
          <DropdownMenuRadioItem value="system">
            <Monitor /> {t("layout.theme.system")}
          </DropdownMenuRadioItem>
          <DropdownMenuRadioItem value="light">
            <Sun /> {t("layout.theme.light")}
          </DropdownMenuRadioItem>
          <DropdownMenuRadioItem value="dark">
            <Moon /> {t("layout.theme.dark")}
          </DropdownMenuRadioItem>
        </DropdownMenuRadioGroup>
        <DropdownMenuSeparator />
        <DropdownMenuLabel>{t("layout.language.label")}</DropdownMenuLabel>
        <DropdownMenuRadioGroup
          value={storedLanguage() ?? "browser"}
          onValueChange={(value) => {
            if (!setLanguage(value === "browser" ? undefined : value)) toast.error(t("layout.language.not_saved"));
          }}
        >
          <DropdownMenuRadioItem value="browser">
            <Languages /> {t("layout.language.browser_shows", { language: browserLanguageName })}
          </DropdownMenuRadioItem>
          {languages.map(({ tag, name }) => (
            <DropdownMenuRadioItem key={tag} value={tag} lang={tag} inset>
              {name}
            </DropdownMenuRadioItem>
          ))}
        </DropdownMenuRadioGroup>
        {user && (
          <>
            <DropdownMenuSeparator />
            <DropdownMenuItem onSelect={() => logout.mutate()}>
              <LogOut /> {t("layout.account.sign_out")}
            </DropdownMenuItem>
          </>
        )}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

type NavCount = { count: number; label: string; warning?: boolean };

function useNavCounts(): Record<string, NavCount[]> {
  const { t } = useTranslation();
  const queue = useQuery({ queryKey: ["queue"], queryFn: () => body(api.GET("/api/v1/queue")) }).data;
  const torrents = useActiveTorrents();
  const troubled = troubledFiles(useDebridAccounts().data);
  const summary = useQuery({
    queryKey: ["health", "summary"],
    queryFn: () => body(api.GET("/api/v1/health/summary")),
  }).data;
  const arr = useQuery({
    queryKey: ["arr-status"],
    queryFn: () => body(api.GET("/api/v1/arr/status")),
    refetchInterval: 30_000,
  }).data;
  const actionNeeded = summary?.find((s) => s.state === "action_needed")?.files ?? 0;
  const arrIssues = arr?.instances.reduce((n, i) => n + i.queue_issues.filter((issue) => issue.kind === "download").length, 0) ?? 0;
  const queueCounts: NavCount[] = [];
  const jobs = (queue?.length ?? 0) + torrents;
  if (jobs > 0) queueCounts.push({ count: jobs, label: t("layout.count.in_queue", { count: jobs }) });
  if (arrIssues) queueCounts.push({ count: arrIssues, label: t("layout.count.arr_issues", { count: arrIssues }), warning: true });
  const healthCounts: NavCount[] = [];
  if (actionNeeded) healthCounts.push({ count: actionNeeded, label: t("layout.count.action_needed", { count: actionNeeded }), warning: true });
  if (troubled) healthCounts.push({ count: troubled, label: t("layout.count.torrent_files", { count: troubled }), warning: true });
  return { "/queue": queueCounts, "/health": healthCounts };
}

export function Nav() {
  const { t } = useTranslation();
  const counts = useNavCounts();
  const debridOnly = useDebridOnly();
  const { pathname } = useLocation();
  return (
    <nav aria-label={t("layout.main_nav")} className="flex flex-col gap-0.5">
      {pages.map(({ to, label, icon: Icon }) => {
        const active = pathname === to || pathname.startsWith(`${to}/`);
        return (
          <Link
            key={to}
            // Without Usenet, the first list of the Queue would always be empty.
            to={to === "/queue" && debridOnly ? "/queue/torrents" : to}
            aria-current={active ? "page" : undefined}
            className={cn(
              "flex h-8 items-center gap-2.5 rounded-md px-2 transition-colors",
              active
                ? "bg-sidebar-accent text-sidebar-accent-foreground"
                : "text-sidebar-foreground/80 hover:bg-sidebar-accent/60 hover:text-sidebar-accent-foreground",
            )}
          >
            <Icon className={cn("size-4", active && "text-primary")} />
            <span className="flex-1">{t(label)}</span>
            {counts[to]?.map((c) => (
              <span key={c.label} className="contents">
                <span
                  aria-hidden
                  className={cn(
                    "min-w-5 rounded-full px-1.5 text-center text-xs leading-5 tabular-nums",
                    c.warning ? "bg-warning/10 text-warning-text" : "bg-foreground/10 text-muted-foreground",
                  )}
                >
                  {num(c.count)}
                </span>
                <span className="sr-only">, {c.label}</span>
              </span>
            ))}
          </Link>
        );
      })}
    </nav>
  );
}

function PageError({ error }: { error: Error }) {
  const { t } = useTranslation();
  return (
    <Alert variant="destructive">
      <CircleAlert />
      <AlertTitle>{t("layout.page_error.title")}</AlertTitle>
      <AlertDescription>
        <p className="font-mono text-xs break-all">{error.message}</p>
        <Button size="sm" variant="outline" onClick={() => window.location.reload()}>
          <RefreshCw /> {t("layout.page_error.reload")}
        </Button>
      </AlertDescription>
    </Alert>
  );
}

class PageBoundary extends Component<{ children: ReactNode }, { error?: Error }> {
  state: { error?: Error } = {};

  static getDerivedStateFromError(error: Error) {
    return { error };
  }

  render() {
    const { error } = this.state;
    return error ? <PageError error={error} /> : this.props.children;
  }
}

/** The live status and the version keep their places while they load, so the account button between them stays put. */
function Footer() {
  return (
    <div className="space-y-1 border-t p-2">
      <Now />
      <Account />
      <Version />
    </div>
  );
}

export function Layout() {
  const { t } = useTranslation();
  const location = useLocation();
  // Keyed to the location it opened at, so any navigation closes it, even to the current page.
  const [openAt, setOpenAt] = useState<string>();
  const open = openAt === location.key;
  const menuLabel = open ? t("layout.menu.close") : t("layout.menu.open");
  const menuButton = useRef<HTMLButtonElement>(null);
  const reconnect = useLiveUpdates();
  // Escape closes the menu and returns focus to its button. A menu or tooltip open inside it closes first: Radix
  // marks the Escape it handled as default-prevented.
  useEffect(() => {
    if (!open) return;
    const close = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented) return;
      setOpenAt(undefined);
      menuButton.current?.focus();
    };
    document.addEventListener("keydown", close);
    return () => document.removeEventListener("keydown", close);
  }, [open]);

  return (
    <div className="flex min-h-screen">
      <a
        href="#main"
        // `not-sr-only` resets the padding, so the focused state sets it again. The focus outline is the base one.
        className="bg-background sr-only z-50 rounded-md border px-3 py-2 text-sm font-medium focus-visible:not-sr-only focus-visible:fixed focus-visible:top-2 focus-visible:left-2 focus-visible:px-3 focus-visible:py-2"
      >
        {t("layout.skip_to_content")}
      </a>
      {/* The banner of the page from `lg`, as the top bar is below it: exactly one of the two shows. */}
      <header className="shell dark bg-sidebar text-foreground sticky top-0 hidden h-screen w-56 shrink-0 flex-col border-r lg:flex">
        <div className="flex h-12 items-center border-b px-4">
          <Brand />
        </div>
        <div className="flex-1 overflow-y-auto p-2">
          <Nav />
        </div>
        <Footer />
      </header>
      <div className="flex min-w-0 flex-1 flex-col">
        <header className="shell dark bg-sidebar text-foreground sticky top-0 z-30 border-b lg:hidden">
          <div className="flex h-12 items-center justify-between px-3">
            <Brand />
            <span className="mr-2 ml-auto">
              <TopBarConnection />
            </span>
            <Tooltip>
              <TooltipTrigger asChild>
                {/* 36px, with a 44px hit area for touch. */}
                <Button
                  ref={menuButton}
                  variant="ghost"
                  size="icon-lg"
                  className="relative -mr-1 after:absolute after:-inset-1"
                  aria-label={menuLabel}
                  aria-expanded={open}
                  aria-controls="menu"
                  onClick={() => setOpenAt(open ? undefined : location.key)}
                >
                  {open ? <X /> : <Menu />}
                </Button>
              </TooltipTrigger>
              <TooltipContent>{menuLabel}</TooltipContent>
            </Tooltip>
          </div>
          {open && (
            <div id="menu" className="max-h-[calc(100dvh-3rem)] overflow-y-auto">
              <div className="border-t p-2">
                <Nav />
              </div>
              <Footer />
            </div>
          )}
        </header>
        <main id="main" tabIndex={-1} className="mx-auto w-full max-w-6xl flex-1 px-4 py-6 outline-none lg:px-8 lg:py-8">
          <ConnectionNotice onRetry={reconnect} />
          <NewBuild>
            <WhatsNew />
          </NewBuild>
          <LibraryBanner />
          <PageBoundary key={location.pathname}>
            <Suspense fallback={<Loading />}>
              <Outlet />
            </Suspense>
          </PageBoundary>
        </main>
      </div>
    </div>
  );
}
