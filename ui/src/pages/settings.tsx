import { type FormEvent, type ReactNode, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  ArrowRight,
  CircleAlert,
  Copy,
  ExternalLink,
  Eye,
  EyeOff,
  KeyRound,
  Loader2,
  Plus,
  Trash2,
  TriangleAlert,
} from "lucide-react";
import { Link, Navigate, NavLink, useBlocker, useNavigate, useParams } from "react-router";
import { toast } from "sonner";
import { cn } from "@/lib/utils";
import { api, body, HttpError, type Schemas } from "../api/client";
import { useAuth } from "../auth";
import { num, pct } from "../format";
import type { MessageKey } from "../i18n";
import {
  copyPending,
  copyText,
  isObject,
  MASK,
  notAPassword,
  type Settings as Doc,
  StaleSettings,
  usePatchSettings,
  useRestart,
  useSettings,
} from "../settings";
import { LibraryPanel, PreviewDialog, type PreviewKind, previewKind, type PreviewRequest } from "../library";
import { BackupsPanel } from "../backups";
import { MaintenancePanel } from "../maintenance";
import { DatabasePanel } from "../database";
import { Alert, AlertAction, AlertDescription } from "@/components/ui/alert";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "@/components/ui/alert-dialog";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { focusSectionTitle } from "@/components/ui/return-focus";
import { Select, SelectContent, SelectGroup, SelectItem, SelectLabel, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Slider } from "@/components/ui/slider";
import { TagInput } from "@/components/ui/tag-input";
import {
  AdvancedSettings,
  choiceCard,
  ConfirmDialog,
  DiscardDialog,
  Failure,
  Field,
  HowItWorks,
  IconButton,
  InfoTip,
  inlineLink,
  Loading,
  Locked,
  NumberInput,
  OptionCards,
  PageHeader,
  SettingsSection,
  SettingsPanel,
  Status,
  TextList,
  Toggle,
  useDiscardGuard,
} from "../ui";
import { ArrInstances } from "./arr";
import { bucketGate, bucketVisibility } from "../par2-bucket";
import { BucketSettings, bucketOffMessage, tested, useBucketCheck, useBucketEstimate } from "./par2-bucket";
import { Notifications } from "./notifications";
import { PerformanceSettings } from "./performance";
import { Providers } from "./providers";

const strategies: { value: Schemas["ImportStrategy"]; title: MessageKey; blurb: MessageKey; switchTo: MessageKey }[] = [
  {
    value: "symlinks",
    title: "settings.library.strategy.symlinks.title",
    blurb: "settings.library.strategy.symlinks.blurb",
    switchTo: "settings.library.strategy.symlinks.switch_to",
  },
  {
    value: "strm",
    title: "settings.library.strategy.strm.title",
    blurb: "settings.library.strategy.strm.blurb",
    switchTo: "settings.library.strategy.strm.switch",
  },
];

function randomKey(): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, "0")).join("");
}

// An empty number input is NaN. JSON alone would make it equal to "Never expire" (null).
const comparable = (value: unknown) => JSON.stringify(value, (_, v) => (Number.isNaN(v) ? "NaN" : v));
const same = (a: unknown, b: unknown) => comparable(a) === comparable(b);
/** The value at a dotted settings path, like `sab.api_key`. */
const at = (doc: unknown, path: string): unknown => path.split(".").reduce((v, k) => (isObject(v) ? v[k] : undefined), doc);

/** Moves `draft` onto `next`: takes the server's value wherever the user left `base` untouched. */
function rebase(draft: unknown, base: unknown, next: unknown): unknown {
  if (same(draft, base)) return next;
  if (!isObject(draft) || !isObject(base) || !isObject(next)) return draft;
  return Object.fromEntries(Object.keys(next).map((k) => [k, rebase(draft[k], base[k], next[k])]));
}

/**
 * What `draft` changed from `base`, shaped for a settings PATCH: objects keep only their
 * changed keys, and any other changed value is sent whole, as the server replaces lists.
 */
function changed(draft: Record<string, unknown>, base: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [key, value] of Object.entries(draft)) {
    const was = base[key];
    if (same(value, was)) continue;
    out[key] = isObject(value) && isObject(was) ? changed(value, was) : value;
  }
  return out;
}

type Group = "platform" | "automation" | "system";

/** The shown name of each group. The group ID, not its name, keys and filters the lists. */
const groupLabels: Record<Group, MessageKey> = {
  platform: "settings.group.platform",
  automation: "settings.group.automation",
  system: "settings.group.system",
};

const categories = [
  { group: "platform", slug: "providers" },
  { group: "platform", slug: "webdav" },
  { group: "platform", slug: "mount" },
  { group: "platform", slug: "performance" },
  { group: "automation", slug: "arr" },
  { group: "automation", slug: "library" },
  { group: "automation", slug: "imports" },
  { group: "automation", slug: "health" },
  { group: "automation", slug: "download-client" },
  { group: "automation", slug: "notifications" },
  { group: "system", slug: "access" },
  { group: "system", slug: "network" },
  { group: "system", slug: "database" },
  { group: "system", slug: "backups" },
  { group: "system", slug: "maintenance" },
  { group: "system", slug: "experiments" },
] as const satisfies readonly { group: Group; slug: string }[];

type Slug = (typeof categories)[number]["slug"];

/** The shown name of each category. */
const categoryTitles: Record<Slug, MessageKey> = {
  providers: "settings.category.providers.title",
  webdav: "settings.category.webdav.title",
  mount: "settings.category.mount.title",
  performance: "settings.category.performance.title",
  arr: "settings.category.arr.title",
  library: "settings.category.library.title",
  imports: "settings.category.imports.title",
  health: "settings.category.health.title",
  "download-client": "settings.category.download_client.title",
  notifications: "settings.category.notifications.title",
  access: "settings.category.access.title",
  network: "settings.category.network.title",
  database: "settings.category.database.title",
  backups: "settings.category.backups.title",
  maintenance: "settings.category.maintenance.title",
  experiments: "settings.category.experiments.title",
};

/** The line under each category name. */
const categoryDescriptions: Record<Slug, MessageKey> = {
  providers: "settings.category.providers.description",
  webdav: "settings.category.webdav.overview",
  mount: "settings.category.mount.description",
  performance: "settings.category.performance.description",
  arr: "settings.category.arr.description",
  library: "settings.category.library.description",
  imports: "settings.category.imports.description",
  health: "settings.category.health.description",
  "download-client": "settings.category.download_client.overview",
  notifications: "settings.category.notifications.description",
  access: "settings.category.access.description",
  network: "settings.category.network.description",
  database: "settings.category.database.description",
  backups: "settings.category.backups.description",
  maintenance: "settings.category.maintenance.description",
  experiments: "settings.category.experiments.overview",
};

/** The discard dialog of each category, one whole message each, because a category name is not inserted into a sentence. */
const categoryDiscards: Record<Slug, MessageKey> = {
  providers: "settings.category.providers.discard",
  webdav: "settings.category.webdav.discard",
  mount: "settings.category.mount.discard",
  performance: "settings.category.performance.discard",
  arr: "settings.category.arr.discard",
  library: "settings.category.library.discard",
  imports: "settings.category.imports.discard",
  health: "settings.category.health.discard",
  "download-client": "settings.category.download_client.discard",
  notifications: "settings.category.notifications.discard",
  access: "settings.category.access.discard",
  network: "settings.category.network.discard",
  database: "settings.category.database.discard",
  backups: "settings.category.backups.discard",
  maintenance: "settings.category.maintenance.discard",
  experiments: "settings.category.experiments.discard",
};

const groups = [...new Set(categories.map((c) => c.group))];

type Category = (typeof categories)[number];

function Section({ category, children }: { category: Category; children: ReactNode }) {
  const { t } = useTranslation();
  return (
    <SettingsSection title={t(categoryTitles[category.slug])} description={t(categoryDescriptions[category.slug])}>
      {children}
    </SettingsSection>
  );
}

function CategoryNav({ current }: { current: Category }) {
  const { t } = useTranslation();
  const navigate = useNavigate();
  return (
    <div>
      <Select value={current.slug} onValueChange={(slug) => void navigate(`/settings/${slug}`)}>
        <SelectTrigger aria-label={t("settings.nav.category")} className="w-full md:hidden">
          <SelectValue />
        </SelectTrigger>
        {/* Opens below the trigger from the first group, not scrolled to the current category. */}
        <SelectContent position="popper">
          {groups.map((group) => (
            <SelectGroup key={group}>
              <SelectLabel>{t(groupLabels[group])}</SelectLabel>
              {categories
                .filter((c) => c.group === group)
                .map((c) => (
                  <SelectItem key={c.slug} value={c.slug}>
                    {t(categoryTitles[c.slug])}
                  </SelectItem>
                ))}
            </SelectGroup>
          ))}
        </SelectContent>
      </Select>
      <nav aria-label={t("settings.title")} className="hidden flex-col gap-5 md:flex">
        {groups.map((group) => (
          <div key={group} className="flex flex-col gap-0.5">
            <p className="text-muted-foreground px-2 pb-1 text-xs font-medium tracking-wide uppercase">{t(groupLabels[group])}</p>
            {categories
              .filter((c) => c.group === group)
              .map((c) => (
                <NavLink
                  key={c.slug}
                  to={`/settings/${c.slug}`}
                  className={({ isActive }) =>
                    cn(
                      "flex h-8 items-center rounded-md px-2 whitespace-nowrap transition-colors",
                      isActive ? "bg-accent text-accent-foreground font-medium" : "text-muted-foreground hover:bg-accent/60 hover:text-foreground",
                    )
                  }
                >
                  {t(categoryTitles[c.slug])}
                </NavLink>
              ))}
          </div>
        ))}
      </nav>
    </div>
  );
}

/** The server's own `sab.manual_category`, so it can be picked again after another choice was saved. */
const DEFAULT_CATEGORY = "uncategorized";

/** The placeholder of a stored secret. Dots read the same in every language. */
const MASK_DOTS = "••••••••";

/** A stored secret shows as hidden; typing replaces it, emptying the field again keeps it, and keys can be revealed or generated. */
function SecretField({
  id,
  label,
  value,
  saved,
  revision,
  cleared,
  saving,
  locked,
  readOnly,
  copyLabel,
  generate,
  reveal,
  clear,
  noAutofill,
  hint,
  tip,
  error,
  action,
  onChange,
}: {
  id: string;
  label: string;
  value: string;
  /** The value the server holds, so an emptied field goes back to a stored secret instead of removing it. */
  saved: string;
  /** Of the settings on the page. Passed in: a settings query of this field's own would refetch when the field
   * appears and move the draft to a revision the user never saw. */
  revision: string;
  /** The IDs of the fields whose Clear button removed the stored key, so an emptied one does not go back to it. Kept
   * with the draft, which outlives this field. */
  cleared: Set<string>;
  /** The field waits for a running save: until that ends, nobody knows which key an emptied field goes back to. */
  saving: boolean;
  locked: boolean;
  /** The label of the Copy button: "Copy API key". */
  copyLabel: string;
  /** Shown and copied only; `action` changes it. */
  readOnly?: boolean;
  generate?: boolean;
  /** Settings path of a key the server may reveal, and the labels of its button: "Reveal API key" and "Hide API key". */
  reveal?: {
    path: "sab.api_key" | "sab.unread_api_key" | "auth.api_key" | "webdav.download_key" | "imports.strm_key";
    label: string;
    hide: string;
  };
  /** The label of the button that removes a stored secret: "Clear saved key". */
  clear?: string;
  /** Not a sign-in password, so password managers stay away. */
  noAutofill?: boolean;
  hint?: ReactNode;
  /** `about` labels the tip button: "About STRM key". */
  tip?: { about: string; text: string };
  error?: ReactNode;
  action?: ReactNode;
  onChange: (value: string) => void;
}) {
  const { t } = useTranslation();
  const [shown, setShown] = useState(false);
  const [revealed, setRevealed] = useState<string>();
  const [failed, setFailed] = useState<ReactNode>();
  const input = useRef<HTMLInputElement>(null);
  const stored = value === MASK;
  const plain = stored ? revealed : value;
  const visible = stored ? !!revealed : shown;
  // A plain password is a short control; keys with buttons need the full width.
  const short = !generate && !reveal && !clear && !action;
  const loadKey = async (): Promise<string> => {
    if (!reveal) throw new Error(t("settings.secret.cannot_reveal"));
    const { value: key } = await body(api.GET("/api/v1/settings/keys/{name}", { params: { path: { name: reveal.path } } }));
    // Removed elsewhere since this page read the settings.
    if (!key) throw new Error(t("settings.secret.gone"));
    return key;
  };
  // The server's reason, or the browser's when the request failed, is English; this page's own messages are not.
  const reason = (e: unknown): ReactNode =>
    (e instanceof HttpError && e.server) || e instanceof TypeError ? (
      <span lang="en">{e.message}</span>
    ) : e instanceof Error ? (
      e.message
    ) : (
      t("settings.secret.reveal_failed")
    );
  const hide = () => {
    setRevealed(undefined);
    setFailed(undefined);
  };
  // Any change to the settings, here or elsewhere, may have replaced the key on the server.
  const latestRevision = useRef(revision);
  useLayoutEffect(() => {
    latestRevision.current = revision;
    hide();
  }, [revision]);
  // Counts the new keys this field was given, so a read of the stored one that is still running is dropped.
  const replaced = useRef(0);
  const replace = (key: string) => {
    replaced.current++;
    if (stored) cleared.delete(id);
    hide();
    onChange(key);
  };
  /** The stored key; nothing when it did not load, which shows the reason, or when the field holds a new one. */
  const load = async () => {
    const started = replaced.current;
    setFailed(undefined);
    for (;;) {
      const read = latestRevision.current;
      const answer = await loadKey().then(
        (key) => ({ key, why: undefined }),
        (e: unknown) => ({ key: undefined, why: reason(e) }),
      );
      if (started !== replaced.current) return;
      if (read !== latestRevision.current) continue;
      setFailed(answer.why);
      return answer.key;
    }
  };
  // Only the last click reveals, so no answer is left that could undo a Hide.
  const reveals = useRef(0);
  const toggle = () => {
    if (!stored || visible) {
      hide();
      setShown(!visible);
      return;
    }
    const click = ++reveals.current;
    void load().then((key) => {
      if (key && click === reveals.current) setRevealed(key);
    });
  };
  // A stored key copies without a Reveal first. Copy fetches it but leaves it masked; only Reveal shows it. The
  // clipboard write starts inside the click (copyPending), so Safari accepts it.
  const copy = () => {
    let missing = false;
    const pending = async () => {
      const key = await load();
      missing = !key;
      if (!key) throw new Error("no key");
      return key;
    };
    void (plain ? copyText(plain) : copyPending(pending()))
      .then(() => toast.success(t("common.copied")))
      // Without a key there is nothing to say here: the field shows why, or holds a new one.
      .catch((e: Error) => missing || toast.error(e.message));
  };
  return (
    <Field
      id={id}
      layout={short ? "row" : undefined}
      label={
        <>
          {label}
          <Locked locked={locked} />
        </>
      }
      aside={tip && <InfoTip label={tip.about}>{tip.text}</InfoTip>}
      hint={
        generate && saved === MASK && !stored && value ? (
          <>
            <span className="text-foreground block">{t("settings.secret.replaces")}</span>
            {hint}
          </>
        ) : (
          hint
        )
      }
      error={
        failed ? (
          <>
            {error}
            {/* Focus stays on the button that failed, so the reason is announced. */}
            <span role="alert" className="block">
              {failed}
            </span>
          </>
        ) : (
          error
        )
      }
    >
      <div className="flex flex-wrap gap-2">
        <Input
          ref={input}
          id={id}
          type={visible ? "text" : "password"}
          className={cn("flex-1 font-mono", !short && "min-w-64")}
          {...(reveal || noAutofill ? notAPassword : { autoComplete: "new-password" })}
          disabled={locked || readOnly}
          // Not disabled, which would take the focus away.
          readOnly={saving}
          placeholder={stored ? MASK_DOTS : t("settings.secret.not_set")}
          value={stored ? (revealed ?? "") : value}
          onChange={(e) => {
            // A new value starts hidden, unless the stored one it replaces was revealed.
            if (stored || !value) setShown(stored && visible);
            replace(e.target.value || (saved === MASK && (stored || !cleared.has(id)) ? MASK : ""));
          }}
        />
        {reveal && value && (
          <IconButton variant="outline" size="icon" label={visible ? reveal.hide : reveal.label} onClick={toggle}>
            {visible ? <EyeOff /> : <Eye />}
          </IconButton>
        )}
        {(plain || (reveal && stored)) && (
          <IconButton variant="outline" size="icon" label={copyLabel} onClick={copy}>
            <Copy />
          </IconButton>
        )}
        {generate && !locked && (
          <Button
            type="button"
            variant="outline"
            disabled={saving}
            onClick={() => {
              replace(randomKey());
              setShown(true);
            }}
          >
            <KeyRound />
            {t("settings.secret.generate")}
          </Button>
        )}
        {clear && stored && !locked && (
          <Button
            type="button"
            variant="outline"
            disabled={saving}
            onClick={() => {
              replace("");
              cleared.add(id);
              // This button goes away with the stored value.
              input.current?.focus();
            }}
          >
            {clear}
          </Button>
        )}
        {!locked && action}
      </div>
    </Field>
  );
}

/** A value to paste elsewhere: shown read-only with a Copy button, beside its label, or below it when it may be `long`. */
function CopyField({
  id,
  label,
  copyLabel,
  value,
  long,
  hint,
}: {
  id: string;
  label: string;
  /** The label of the Copy button: "Copy host". */
  copyLabel: string;
  value: string;
  long?: boolean;
  hint?: ReactNode;
}) {
  const { t } = useTranslation();
  return (
    <Field id={id} layout={long ? undefined : "row"} label={label} hint={hint}>
      <div className="flex gap-2">
        <Input id={id} readOnly className="font-mono" value={value} />
        {value && (
          <IconButton
            variant="outline"
            size="icon"
            label={copyLabel}
            onClick={() =>
              void copyText(value)
                .then(() => toast.success(t("common.copied")))
                .catch((e: Error) => toast.error(e.message))
            }
          >
            <Copy />
          </IconButton>
        )}
      </div>
    </Field>
  );
}

/** A value to set elsewhere that nobody copies: plain text beside its label, so it does not look like a field to edit. */
function TextRow({ label, value, hint }: { label: string; value: string; hint?: ReactNode }) {
  return (
    <Field layout="row" label={label} hint={hint}>
      <p className="md:pt-1.5">{value}</p>
    </Field>
  );
}

/** A setting that changes library files: saved through a preview, not the Save button. */
function PreviewedInput({
  id,
  saved,
  locked,
  placeholder,
  onPreview,
}: {
  id: string;
  saved: string;
  locked: boolean;
  placeholder?: string;
  onPreview: (value: string) => void;
}) {
  const { t } = useTranslation();
  const [value, setValue] = useState(saved);
  useEffect(() => setValue(saved), [saved]);
  return (
    <div className="flex gap-2">
      <Input
        id={id}
        className="font-mono"
        placeholder={placeholder}
        disabled={locked}
        value={value}
        onChange={(e) => setValue(e.target.value)}
      />
      {value.trim() !== saved && (
        <Button type="button" variant="outline" onClick={() => onPreview(value.trim())}>
          {t("settings.preview_change")}
        </Button>
      )}
    </div>
  );
}

type LibraryDir = Schemas["LibraryDir"];

/** Library folders as seen here, each with the path the Arrs see it under. */
function LibraryDirs({ value, locked, onChange }: { value: LibraryDir[]; locked: boolean; onChange: (value: LibraryDir[]) => void }) {
  const { t } = useTranslation();
  const set = (i: number, dir: Partial<LibraryDir>) => onChange(value.map((d, j) => (j === i ? { ...d, ...dir } : d)));
  return (
    <div className="@container space-y-2">
      {value.length === 0 && <p className="text-muted-foreground text-xs">{t("settings.library.dirs.empty")}</p>}
      {value.length > 0 && (
        <div className="text-muted-foreground hidden grid-cols-[1fr_1fr_2rem] gap-2 text-xs @xl:grid" aria-hidden>
          <span>{t("settings.library.dirs.here")}</span>
          <span>{t("settings.library.dirs.arr")}</span>
        </div>
      )}
      {value.map((d, i) => (
        <div key={i} className="grid grid-cols-[1fr_auto] gap-x-2 gap-y-1.5 pb-2 @xl:grid-cols-[1fr_1fr_auto] @xl:pb-0">
          <span aria-hidden className="text-muted-foreground col-span-2 text-xs @xl:hidden">
            {t("settings.library.dirs.here")}
          </span>
          <Input
            aria-label={t("settings.library.dirs.here")}
            className="col-span-2 font-mono @xl:col-span-1"
            // A path is the same in every language. i18next-instrument-ignore-next-line
            placeholder="/media/tv"
            pattern="/.*"
            required
            disabled={locked}
            value={d.path}
            onChange={(e) => set(i, { path: e.target.value })}
          />
          <span aria-hidden className="text-muted-foreground col-span-2 text-xs @xl:hidden">
            {t("settings.library.dirs.arr")}
          </span>
          <Input
            aria-label={t("settings.library.dirs.arr_label")}
            className="font-mono"
            // Empty means the same path, so the folder here is the example.
            placeholder={d.path || "/tv"}
            pattern="/.*"
            disabled={locked}
            value={d.arr_path}
            onChange={(e) => set(i, { arr_path: e.target.value })}
          />
          <IconButton
            size="icon"
            label={t("settings.library.dirs.remove", { index: i + 1 })}
            disabled={locked}
            onClick={() => onChange(value.filter((_, j) => j !== i))}
          >
            <Trash2 />
          </IconButton>
        </div>
      ))}
      <Button type="button" variant="outline" size="sm" disabled={locked} onClick={() => onChange([...value, { path: "", arr_path: "" }])}>
        <Plus /> {t("settings.library.dirs.add")}
      </Button>
    </div>
  );
}

/** Keeps a focused control above the save bar: the browser scrolls as if the page ended where the bar starts. */
const reserveSaveBar = (bar: HTMLDivElement | null) => {
  if (!bar) return;
  const page = document.documentElement;
  let height = innerHeight;
  const reserve = () => {
    const before = height;
    height = innerHeight;
    page.style.scrollPaddingBottom = `${bar.offsetHeight}px`;
    // The bar also appears over a field that is being edited. A control below the window is one the user scrolled away from.
    const focused = document.activeElement;
    if (!focused || bar.contains(focused) || !bar.closest("main")?.contains(focused)) return;
    const { top, bottom } = focused.getBoundingClientRect();
    if (top < before && bottom > bar.getBoundingClientRect().top) focused.scrollIntoView({ block: "nearest" });
  };
  // Its height changes with the message in it and with the width of the page.
  const observer = new ResizeObserver(reserve);
  observer.observe(bar);
  addEventListener("resize", reserve);
  return () => {
    observer.disconnect();
    removeEventListener("resize", reserve);
    page.style.scrollPaddingBottom = "";
  };
};

/** Offers a restart when a save starts needing one, and keeps offering it until then. */
function RestartBanner({ required }: { required: boolean }) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const was = useRef(required);
  useEffect(() => {
    if (required && !was.current) setOpen(true);
    was.current = required;
  }, [required]);
  const restart = useRestart();
  // Kept fresh by the `live` server-sent event.
  const live = useQuery({ queryKey: ["live"], queryFn: () => body(api.GET("/api/v1/live")), staleTime: Infinity }).data;
  const reads = live?.reads.length ?? 0;
  const imports = live?.imports.length ?? 0;
  const run = () =>
    restart.mutate(undefined, {
      onSuccess: () => {
        toast.success(t("settings.restart.done"));
        setOpen(false);
      },
    });

  return (
    <>
      {required && (
        <Alert className="mb-6">
          <TriangleAlert className="text-warning-text" />
          <AlertDescription>{t("settings.restart.banner")}</AlertDescription>
          <AlertAction>
            <Button type="button" variant="outline" size="xs" disabled={restart.isPending} onClick={() => setOpen(true)}>
              {t("settings.restart.open")}
            </Button>
          </AlertAction>
        </Alert>
      )}
      <AlertDialog open={open} onOpenChange={(o) => !restart.isPending && setOpen(o)}>
        <AlertDialogContent>
          <AlertDialogHeader>
            <AlertDialogTitle>{t("settings.restart.title")}</AlertDialogTitle>
            <AlertDialogDescription>
              {/* Whole sentences, each its own message, shown one after another. */}
              {[
                t("settings.restart.affected"),
                reads + imports === 0 && t("settings.restart.idle"),
                reads > 0 && t("settings.restart.streams", { count: reads }),
                imports > 0 && t("settings.restart.imports", { count: imports }),
              ]
                .filter(Boolean)
                .join(" ")}
            </AlertDialogDescription>
          </AlertDialogHeader>
          {restart.isError && <Failure error={restart.error} />}
          <AlertDialogFooter>
            <AlertDialogCancel disabled={restart.isPending}>{t("common.cancel")}</AlertDialogCancel>
            <AlertDialogAction
              disabled={restart.isPending}
              onClick={(e) => {
                e.preventDefault();
                run();
              }}
            >
              {restart.isPending ? (
                <>
                  <Loader2 className="animate-spin" /> {t("settings.restart.restarting")}
                </>
              ) : (
                t("settings.restart.confirm")
              )}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
    </>
  );
}

const API_DOCS = "https://www.infinidysk.com/v2/reference/api/";

/**
 * Where scripts find the admin API: the docs, the OpenAPI spec and, when on, the API browser.
 * `browser` is undefined while the status loads, so neither the button nor the hint flashes.
 */
function ApiReference({ browser }: { browser: boolean | undefined }) {
  const { t } = useTranslation();
  const links: { href: string; text: MessageKey }[] = [
    { href: API_DOCS, text: "settings.access.api.docs" },
    { href: "/api/v1/openapi.json", text: "settings.access.api.spec" },
  ];
  // t("settings.access.api.browser")
  if (browser) links.push({ href: "/api/v1/docs", text: "settings.access.api.browser" });
  return (
    <Field
      label={t("settings.access.api.label")}
      hint={
        browser === false ? (
          <Trans i18nKey="settings.access.api.hint_no_browser" components={{ code: <code /> }} />
        ) : (
          <Trans i18nKey="settings.access.api.hint" components={{ code: <code /> }} />
        )
      }
    >
      <div className="flex flex-wrap gap-2">
        {links.map(({ href, text }) => (
          <Button key={href} variant="outline" size="sm" asChild>
            <a href={href} target="_blank" rel="noreferrer">
              <ExternalLink />
              {t(text)}
            </a>
          </Button>
        ))}
      </div>
    </Field>
  );
}

/** The end of "Save or discard your changes first, then …", one whole message per preview. */
const refusedMessages: Record<PreviewKind, MessageKey> = {
  symlinks: "settings.save.refused.symlinks",
  strm: "settings.save.refused.strm",
  new_key: "settings.save.refused.new_key",
  public_url: "settings.save.refused.public_url",
  mount_dir: "settings.save.refused.mount_dir",
  saved: "settings.save.refused.saved",
};

export function Settings() {
  const { t } = useTranslation();
  const { category: slug } = useParams();
  const category = categories.find((c) => c.slug === slug);
  const settings = useSettings();
  const save = usePatchSettings();
  const auth = useAuth();
  const status = useQuery({
    queryKey: ["status"],
    queryFn: () => body(api.GET("/api/v1/status")),
    enabled: slug === "mount" || slug === "access",
  }).data;
  const [draft, setDraft] = useState<Doc | null>(null);
  const bucketCheck = useBucketCheck();
  const bucketTest = useRef<HTMLButtonElement>(null);
  const saveButton = useRef<HTMLButtonElement>(null);
  const [shortenHistory, setShortenHistory] = useState(false);
  // Keep the typed period while "Never expire" temporarily replaces it in the draft.
  const previousHistoryDays = useRef<number | null>(null);
  const [bucketOff, setBucketOff] = useState(false);
  const bucketView = slug === "health" && settings.data ? bucketVisibility(settings.data) : "hidden";
  const bucketEstimate = useBucketEstimate(bucketView === "settings");
  const [preview, setPreview] = useState<PreviewRequest | null>(null);
  const [refused, setRefused] = useState<PreviewRequest | null>(null);
  // Remounts the category input, whose unfinished text is not in the draft.
  const [discards, setDiscards] = useState(0);
  // The secrets whose Clear button was used, for `SecretField`.
  const [cleared] = useState(() => new Set<string>());
  // The server's answer the draft started from, so updates from elsewhere keep the user's edits.
  const base = useRef<Schemas["SettingsView"] | null>(null);
  // The draft the last save sent, so a field error goes once the user edits that field.
  const submitted = useRef<Doc | null>(null);
  // The drafts sent since `base`, oldest first, until the page knows whether the server stored them.
  const inFlight = useRef<Doc[]>([]);
  // The draft on the page now, so a finished save knows whether edits followed it.
  const latest = useRef(draft);
  useLayoutEffect(() => {
    latest.current = draft;
  }, [draft]);
  const saving = save.isPending;
  // A save failed and no read told how it ended, so the server may hold what it sent. Only a read ends this, not
  // Discard or leaving the page. Browsers may round the clock; a read at the same time counts as older, which only
  // keeps the buttons enabled and the maintenance jobs waiting.
  const unread = settings.dataUpdatedAt <= save.unreadSince;
  // Discard drops the error and the draft, so nothing is left to save even while the settings are unread.
  const unconfirmed = save.isError && unread;
  useEffect(() => {
    // Server data waits while a save runs: only its end tells what the draft is based on.
    if (!settings.data || saving || unconfirmed) return;
    const next = settings.data.settings;
    // React may run the updater after this effect returns, so it must not read the ref.
    const prev = base.current?.settings;
    const sent = inFlight.current;
    setDraft((d) => {
      if (!d || !prev) return next;
      // An edit made after a save was sent stays, even one back to the old value.
      let doc = next;
      let from = prev;
      for (const to of [...sent, d]) {
        doc = rebase(to, from, doc) as Doc;
        from = to;
      }
      return doc;
    });
    base.current = settings.data;
    inFlight.current = [];
  }, [settings.data, saving, unconfirmed]);
  // Until the end of a save is known, even the old value is a change from what it sent.
  const dirty = !!draft && !!settings.data && (saving || unconfirmed || !same(draft, settings.data.settings));
  // An open notification sheet with unsaved edits. It saves on its own, so only leaving the page checks it.
  const [sheetDirty, setSheetDirty] = useState(false);
  // Text in the category input that is not a category yet, so the draft does not have it.
  const [unfinished, setUnfinished] = useState(false);
  const leaving = dirty || sheetDirty || unfinished;
  const blocker = useBlocker(({ currentLocation, nextLocation }) => leaving && currentLocation.pathname !== nextLocation.pathname);
  useEffect(() => {
    if (!leaving) return;
    const warn = (e: BeforeUnloadEvent) => e.preventDefault();
    addEventListener("beforeunload", warn);
    return () => removeEventListener("beforeunload", warn);
  }, [leaving]);

  if (slug === "admin-api" || slug === "authentication") return <Navigate to="/settings/access" replace />;
  if (slug === "support") return <Navigate to="/system" replace />;
  if (!category) return <Navigate to={`/settings/${categories[0].slug}`} replace />;
  if (settings.isPending) return <Loading />;
  // A failed refresh must leave the cached settings and any open editor mounted.
  if (!settings.data) return <Failure error={settings.error} />;
  if (!draft) return <Loading />;

  const view = settings.data;
  const locked = (path: string) => view.locked.some((l) => l === path || path.startsWith(`${l}.`) || l.startsWith(`${path}.`));
  const patch = <K extends keyof Doc>(key: K, value: Partial<Doc[K]>) =>
    setDraft((d) => (d ? { ...d, [key]: { ...d[key], ...value } } : d));
  const discard = () => {
    setDraft(view.settings);
    previousHistoryDays.current = null;
    setDiscards((n) => n + 1);
    inFlight.current = [];
    setRefused(null);
    save.reset();
    // The settings on the page may be older than what the failed save stored.
    if (unread) void settings.refetch();
  };
  const saved = view.settings;
  const defaults = view.advanced_defaults;
  const historyDays = draft.queue.history_retention_days;
  const setNeverExpire = (never: boolean) => {
    const days = previousHistoryDays.current ?? saved.queue.history_retention_days ?? defaults.history_retention_days;
    previousHistoryDays.current = never && Number.isFinite(historyDays) ? historyDays : null;
    patch("queue", { history_retention_days: never ? null : days });
  };
  const secrets = { revision: view.revision, cleared, saving };
  const ssoSaved = saved.auth.oidc.issuer !== "";
  const proven = auth.data?.method === "sso" && auth.data.sso_current;
  // What the SSO proof covers: not the display name, and the public URL only while it supplies the redirect URI.
  const proofFields = ({ display_name: _, ...rest }: Schemas["Oidc"]) => rest;
  const ssoEdited =
    !same(proofFields(draft.auth.oidc), proofFields(saved.auth.oidc)) ||
    (!saved.auth.oidc.redirect_uri && draft.network.public_url !== saved.network.public_url);
  // Only saved-on → off needs proof; with password sign-in already off, SSO stays editable.
  const passwordOff =
    (saved.auth.local_login || !ssoSaved) && !(draft.auth.local_login || draft.auth.oidc.issuer.trim() === "");
  const passwordOffRefusal = !passwordOff
    ? undefined
    : ssoEdited
      ? t("settings.access.local_login.refused_edited")
      : !proven
        ? t("settings.access.local_login.refused_unproven")
        : undefined;
  // Setting SSO up keeps password sign-in on until an SSO sign-in has worked.
  const oidc = (v: Partial<Schemas["Oidc"]>) =>
    patch("auth", { oidc: { ...draft.auth.oidc, ...v }, ...(!ssoSaved && { local_login: true }) });
  const callback = `${draft.network.public_url || window.location.origin}/auth/oidc/callback`;
  const bucket = bucketGate(view.settings.par2_bucket, view.revision, draft.par2_bucket, tested(bucketCheck));
  const send = () => {
    // Only what this page changed, on the revision it was read at: a stale page must not
    // revert the provider proxy or any other setting saved elsewhere. That is `base`, not
    // `view`, which may be newer than the draft while nobody knows how the last save ended.
    const from = base.current ?? view;
    submitted.current = draft;
    inFlight.current.push(draft);
    save.mutate({ revision: from.revision, changes: changed(draft, from.settings) }, {
      onSuccess: () => {
        // What was sent is saved, so the effect above replaces it with the server's version (secrets come back
        // masked) and keeps the edits made since.
        base.current = { ...from, settings: draft };
        inFlight.current = [];
        if (latest.current === draft) previousHistoryDays.current = null;
        setRefused(null);
        // The save moved the revision, so an earlier test no longer counts.
        bucketCheck.reset();
        // The save bar goes away unless edits followed; the page must not jump to its top on every save.
        if (document.activeElement === saveButton.current && same(latest.current, draft)) focusSectionTitle({ preventScroll: true });
        // The save bar stays for those edits, and the usual corner would cover its buttons.
        toast.success(t("settings.save.done"), same(latest.current, draft) ? undefined : { position: "top-right" });
      },
    });
  };
  const submit = (event: FormEvent) => {
    event.preventDefault();
    if (!dirty || save.isPending) return;
    if (passwordOffRefusal) {
      toast.error(passwordOffRefusal);
      return;
    }
    // The save bar says why; the test button is where the user fixes it.
    if (bucket.blocked) {
      bucketTest.current?.scrollIntoView({ block: "center" });
      bucketTest.current?.focus({ preventScroll: true });
      return;
    }
    const before = (base.current ?? view).settings.queue.history_retention_days;
    if (historyDays != null && (before == null || historyDays < before)) {
      setShortenHistory(true);
      return;
    }
    // Eviction can change this count while the page is open. Always confirm.
    if (bucket.turningOff) {
      void bucketEstimate.refetch();
      setBucketOff(true);
      return;
    }
    send();
  };
  /** A setting's label. Its `InfoTip` goes in the field's `aside`, so the tip's name stays out of the control's name. */
  const label = (text: string, path: string) => (
    <>
      {text}
      <Locked locked={locked(path)} />
    </>
  );
  /** Whether the last save failed on this field, edited since or not. */
  const rejected = (path: string) => save.error instanceof HttpError && save.error.path === path;
  /**
   * The save error, on the field it is about, until that field or a field in `also`
   * changes. `also` lists the other fields the server check reads.
   */
  const invalid = (path: string, ...also: string[]) =>
    save.error instanceof HttpError &&
    save.error.path === path &&
    [path, ...also].every((p) => same(at(draft, p), at(submitted.current, p)))
      ? save.error.message
      : undefined;
  /** `invalid()` for a field on this page: the server writes the message, so it is marked as English. */
  const fieldError = (path: string, ...also: string[]) => {
    const message = invalid(path, ...also);
    return message && <span lang="en">{message}</span>;
  };
  type Groups = Pick<Doc, "health" | "queue" | "mount" | "webdav"> & { "auth.oidc": Schemas["Oidc"] };
  const advanced = <S extends keyof Groups>(section: S, key: keyof Groups[S] & keyof typeof defaults) => {
    const path = `${section}.${key}`;
    const reset = () => {
      const value = { [key]: defaults[key] };
      if (section === "auth.oidc") oidc(value);
      else patch(section, value);
    };
    return { changed: at(draft, path) !== defaults[key], reset: locked(path) ? undefined : reset, error: fieldError(path) };
  };
  const address = new URL(URL.canParse(saved.network.public_url) ? saved.network.public_url : location.origin);
  const urlBase = address.pathname.replace(/\/+$/, "");
  const addressHint = saved.network.public_url ? (
    <Trans i18nKey="settings.address.public_url_link" components={{ settings_link: <Link to="/settings/network" className={inlineLink} /> }} />
  ) : (
    t("settings.address.browser")
  );
  /** Changes that convert library files go through a preview of the saved settings. */
  const previewChange = (req: PreviewRequest) => {
    if (dirty) setRefused(req);
    else setPreview(req);
  };

  return (
    <>
      <PageHeader title={t("settings.title")} description={t("settings.description")} tab={[t(categoryTitles[category.slug]), t("settings.title")]} />
      {settings.isError && <Failure error={settings.error} />}
      <RestartBanner required={view.restart_required} />
      <div className="grid gap-6 md:grid-cols-[12rem_1fr] md:gap-10">
        <CategoryNav current={category} />
        <div className="min-w-0">
          {category.slug === "providers" && <Providers title={t(categoryTitles[category.slug])} description={t(categoryDescriptions[category.slug])} />}
          {category.slug === "arr" && <ArrInstances title={t(categoryTitles[category.slug])} description={t(categoryDescriptions[category.slug])} />}
          {category.slug === "notifications" && (
            <Notifications
              title={t(categoryTitles[category.slug])}
              description={t(categoryDescriptions[category.slug])}
              onDirtyChange={setSheetDirty}
            />
          )}
          {category.slug === "database" && <DatabasePanel title={t(categoryTitles[category.slug])} description={t(categoryDescriptions[category.slug])} />}
          <form id="settings" onSubmit={submit}>
            {category.slug === "download-client" && (
              <Section category={category}>
                <SettingsPanel title={t("settings.sab.connection")}>
                  <CopyField
                    id="sab-host"
                    label={t("settings.sab.host")}
                    copyLabel={t("settings.sab.copy_host")}
                    value={address.hostname}
                    long
                    hint={addressHint}
                  />
                  <CopyField
                    id="sab-port"
                    label={t("settings.sab.port")}
                    copyLabel={t("settings.sab.copy_port")}
                    value={address.port || (address.protocol === "https:" ? "443" : "80")}
                  />
                  {address.protocol === "https:" ? (
                    <TextRow label={t("settings.sab.ssl")} value={t("settings.sab.ssl_yes")} hint={t("settings.sab.ssl_yes_hint")} />
                  ) : (
                    <TextRow label={t("settings.sab.ssl")} value={t("settings.sab.ssl_no")} hint={t("settings.sab.ssl_no_hint")} />
                  )}
                  {urlBase ? (
                    <CopyField
                      id="sab-url-base"
                      label={t("settings.sab.url_base")}
                      copyLabel={t("settings.sab.copy_url_base")}
                      value={urlBase}
                    />
                  ) : (
                    <TextRow
                      label={t("settings.sab.url_base")}
                      value={t("settings.sab.url_base_none")}
                      hint={t("settings.sab.url_base_none_hint")}
                    />
                  )}
                </SettingsPanel>
                <SettingsPanel title={t("settings.sab.arr_access")}>
                  <SecretField
                    {...secrets}
                    id="sab-key"
                    label={t("settings.sab.api_key")}
                    copyLabel={t("settings.sab.api_key_copy")}
                    value={draft.sab.api_key}
                    saved={saved.sab.api_key}
                    locked={locked("sab.api_key")}
                    generate
                    reveal={{ path: "sab.api_key", label: t("settings.sab.api_key_reveal"), hide: t("settings.sab.api_key_hide") }}
                    hint={t("settings.sab.api_key_access")}
                    onChange={(api_key) => patch("sab", { api_key })}
                  />
                </SettingsPanel>
                <SettingsPanel title={t("settings.sab.streaming_access")}>
                  <SecretField
                    {...secrets}
                    id="sab-unread-key"
                    label={t("settings.sab.unread_key")}
                    copyLabel={t("settings.sab.unread_key_copy")}
                    value={draft.sab.unread_api_key}
                    saved={saved.sab.unread_api_key}
                    locked={locked("sab.unread_api_key")}
                    generate
                    reveal={{ path: "sab.unread_api_key", label: t("settings.sab.unread_key_reveal"), hide: t("settings.sab.unread_key_hide") }}
                    hint={
                      <Trans
                        i18nKey="settings.sab.unread_key_access"
                        components={{ settings_link: <Link to="/settings/maintenance" className={inlineLink} /> }}
                      />
                    }
                    error={fieldError("sab.unread_api_key", "sab.api_key")}
                    clear={t("settings.sab.clear_key")}
                    onChange={(unread_api_key) => patch("sab", { unread_api_key })}
                  />
                </SettingsPanel>
                <SettingsPanel title={t("settings.sab.categories_scope")}>
                  <Field
                    id="categories"
                    label={label(t("settings.sab.categories"), "sab.categories")}
                    hint={t("settings.sab.categories_hint")}
                  >
                    <TagInput
                      key={discards}
                      id="categories"
                      disabled={locked("sab.categories")}
                      remove={(name) => t("settings.sab.categories_remove", { name })}
                      invalid={t("settings.sab.categories_invalid")}
                      onUnfinished={setUnfinished}
                      value={draft.sab.categories}
                      onChange={(categories) => patch("sab", { categories })}
                    />
                  </Field>
                  <Field
                    id="manual-category"
                    layout="row"
                    label={label(t("settings.sab.default_category"), "sab.manual_category")}
                    hint={t("settings.sab.default_category_hint")}
                    error={fieldError("sab.manual_category")}
                  >
                    <Select
                      disabled={locked("sab.manual_category")}
                      value={draft.sab.manual_category}
                      onValueChange={(manual_category) => patch("sab", { manual_category })}
                    >
                      <SelectTrigger id="manual-category" className="w-full">
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        {/* The choice in use stays listed after its category is removed, and clients are still offered it. */}
                        {[...new Set([DEFAULT_CATEGORY, saved.sab.manual_category, draft.sab.manual_category, ...draft.sab.categories])].map((c) => (
                          <SelectItem key={c} value={c}>
                            {c}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  </Field>
                </SettingsPanel>
              </Section>
            )}

            {category.slug === "library" && (
              <Section category={category}>
                <div className="space-y-1.5">
                  <Label>{label(t("settings.library.strategy.label"), "imports.strategy")}</Label>
                  <div className="grid gap-2 sm:grid-cols-2">
                    {strategies.map(({ value, title, blurb, switchTo }) =>
                      saved.imports.strategy === value ? (
                        <div key={value} className={cn(choiceCard, "border-primary ring-primary ring-1")}>
                          <span className="flex items-center gap-1.5 font-medium">
                            {t(title)}
                            <Badge variant="secondary">{t("settings.library.strategy.current")}</Badge>
                          </span>
                          <span className="text-muted-foreground mt-1 block text-xs">{t(blurb)}</span>
                        </div>
                      ) : (
                        <button
                          key={value}
                          type="button"
                          disabled={locked("imports.strategy")}
                          onClick={() => previewChange({ strategy: value })}
                          className={cn(choiceCard, "hover:bg-accent/60")}
                        >
                          <span className="font-medium">{t(title)}</span>
                          <span className="text-muted-foreground mt-1 block text-xs">{t(blurb)}</span>
                          <span className="text-primary mt-2 flex items-center gap-1 text-xs font-medium">
                            {t(switchTo)}
                            <ArrowRight className="size-3.5" />
                          </span>
                        </button>
                      ),
                    )}
                  </div>
                  <p className="text-muted-foreground text-xs">
                    {saved.imports.strategy === "symlinks" ? (
                      <Trans
                        i18nKey="settings.library.strategy.note_symlinks"
                        components={{ settings_link: <Link to="/settings/mount" className={inlineLink} /> }}
                      />
                    ) : (
                      t("settings.library.strategy.note_strm")
                    )}
                  </p>
                </div>
                <LibraryPanel onPreview={previewChange} />
                {saved.imports.strategy === "strm" &&
                  draft.arr_instances.some((a) => a.enabled && (a.profile === "lidarr" || a.profile === "chaptarr")) && (
                    <Alert>
                      <TriangleAlert className="text-warning-text" />
                      <AlertDescription>{t("settings.library.no_strm_arrs")}</AlertDescription>
                    </Alert>
                  )}
                <SettingsPanel title={t("settings.library.dirs.panel")}>
                  <Field
                    label={label(t("settings.library.dirs.label"), "imports.library_dirs")}
                    aside={<InfoTip label={t("settings.library.dirs.about")}>{t("settings.library.dirs.tip")}</InfoTip>}
                    hint={t("settings.library.dirs.hint")}
                    error={fieldError("imports.library_dirs")}
                  >
                    <LibraryDirs
                      value={draft.imports.library_dirs}
                      locked={locked("imports.library_dirs")}
                      onChange={(library_dirs) => patch("imports", { library_dirs })}
                    />
                  </Field>
                </SettingsPanel>
                {saved.imports.strategy === "strm" && (
                  <SettingsPanel title={t("settings.library.strm.panel")}>
                    <Field
                      id="strm-dir"
                      label={label(t("settings.library.strm.dir"), "imports.strm_dir")}
                      hint={t("settings.library.strm.dir_hint")}
                      error={fieldError("imports.strm_dir")}
                    >
                      <Input
                        id="strm-dir"
                        className="font-mono"
                        required
                        pattern="/.*"
                        disabled={locked("imports.strm_dir")}
                        value={draft.imports.strm_dir}
                        onChange={(e) => patch("imports", { strm_dir: e.target.value })}
                      />
                    </Field>
                    <Field
                      label={t("settings.library.strm.address")}
                      hint={
                        <Trans
                          i18nKey="settings.library.strm.address_hint"
                          components={{ settings_link: <Link to="/settings/network" className={inlineLink} /> }}
                        />
                      }
                    >
                      {draft.network.public_url ? (
                        <p className="bg-muted/50 truncate rounded-md border px-2.5 py-1.5 font-mono text-sm">
                          {draft.network.public_url}
                        </p>
                      ) : (
                        <Alert variant="destructive">
                          <CircleAlert />
                          <AlertDescription>{t("settings.library.strm.no_address")}</AlertDescription>
                        </Alert>
                      )}
                    </Field>
                    <SecretField
                      {...secrets}
                      id="strm-key"
                      label={t("settings.library.strm.key")}
                      copyLabel={t("settings.library.strm.key_copy")}
                      value={draft.imports.strm_key}
                      saved={saved.imports.strm_key}
                      locked={locked("imports.strm_key")}
                      readOnly
                      reveal={{ path: "imports.strm_key", label: t("settings.library.strm.key_reveal"), hide: t("settings.library.strm.key_hide") }}
                      hint={t("settings.library.strm.key_hint")}
                      tip={{ about: t("settings.library.strm.key_about"), text: t("settings.library.strm.key_tip") }}
                      action={
                        <Button type="button" variant="outline" onClick={() => previewChange({ new_key: true })}>
                          <KeyRound />
                          {t("settings.library.strm.new_key")}
                        </Button>
                      }
                      onChange={(strm_key) => patch("imports", { strm_key })}
                    />
                  </SettingsPanel>
                )}
              </Section>
            )}

            {category.slug === "imports" && (
              <Section category={category}>
                <SettingsPanel title={t("settings.imports.panel")}>
                  <Field
                    id="queue-concurrency"
                    layout="row"
                    label={
                      <span className="flex w-full justify-between">
                        {/* The slider is named by its aria-label, so the tip may sit in the label here. */}
                        <span className="flex items-center gap-2">
                          {label(t("settings.imports.concurrency"), "queue.concurrency")}
                          <InfoTip label={t("settings.imports.concurrency_about")}>{t("settings.imports.concurrency_tip")}</InfoTip>
                        </span>
                        <span className="font-mono tabular-nums">{num(draft.queue.concurrency)}</span>
                      </span>
                    }
                    hint={t("settings.imports.concurrency_hint")}
                    error={fieldError("queue.concurrency")}
                  >
                    <Slider
                      id="queue-concurrency"
                      aria-label={t("settings.imports.concurrency")}
                      min={1}
                      max={10}
                      step={1}
                      disabled={locked("queue.concurrency")}
                      value={[draft.queue.concurrency]}
                      onValueChange={([concurrency]) => patch("queue", { concurrency })}
                    />
                  </Field>
                  <Field
                    label={label(t("settings.imports.blocklist"), "queue.extra_blocklist")}
                    hint={<Trans i18nKey="settings.imports.blocklist_hint" components={{ code: <code /> }} />}
                  >
                    <TextList
                      value={draft.queue.extra_blocklist}
                      locked={locked("queue.extra_blocklist")}
                      onChange={(extra_blocklist) => patch("queue", { extra_blocklist })}
                      item={(n) => t("settings.imports.blocklist_item", { index: n })}
                      remove={(n) => t("settings.imports.blocklist_remove", { index: n })}
                      add={t("settings.imports.blocklist_add")}
                      // A filename pattern is the same in every language. i18next-instrument-ignore-next-line
                      placeholder="*.txt"
                      empty={t("settings.imports.blocklist_empty")}
                    />
                  </Field>
                </SettingsPanel>
                <SettingsPanel title={t("settings.imports.arr_queue")}>
                  <Toggle
                    id="queue-management"
                    label={label(t("settings.imports.clear_stuck"), "arr.queue_management")}
                    aside={<InfoTip label={t("settings.imports.clear_stuck_about")}>{t("settings.imports.clear_stuck_tip")}</InfoTip>}
                    hint={t("settings.imports.clear_stuck_hint")}
                    disabled={locked("arr.queue_management")}
                    checked={draft.arr.queue_management}
                    onChange={(queue_management) => patch("arr", { queue_management })}
                  />
                </SettingsPanel>
                <AdvancedSettings
                  summary={t("settings.imports.advanced")}
                  fields={{
                    "health-import-percent": advanced("health", "import_check_percent"),
                    "queue-verify-article-offsets": advanced("queue", "verify_article_offsets"),
                    "queue-nzb-user-agent": advanced("queue", "nzb_user_agent"),
                    "queue-history": advanced("queue", "history_retention_days"),
                    "queue-retention": advanced("queue", "nzb_retention_days"),
                  }}
                >
                  <SettingsPanel>
                    <Field
                      id="health-import-percent"
                      layout="row"
                      label={
                        <span className="flex w-full flex-wrap items-center justify-between gap-2">
                          {label(t("settings.imports.sample"), "health.import_check_percent")}
                          <span className="font-mono tabular-nums">
                            {draft.health.import_check_percent === 100 ? t("settings.every_segment") : pct(draft.health.import_check_percent)}
                          </span>
                        </span>
                      }
                      hint={t("settings.imports.sample_cost")}
                    >
                      <Slider
                        id="health-import-percent"
                        aria-label={t("settings.imports.sample")}
                        aria-valuetext={draft.health.import_check_percent === 100 ? t("settings.every_segment") : pct(draft.health.import_check_percent)}
                        min={5}
                        max={100}
                        step={5}
                        disabled={locked("health.import_check_percent")}
                        value={[draft.health.import_check_percent]}
                        onValueChange={([import_check_percent]) => patch("health", { import_check_percent })}
                      />
                    </Field>
                    <Toggle
                      id="queue-verify-article-offsets"
                      label={label(t("settings.imports.verify_offsets"), "queue.verify_article_offsets")}
                      hint={t("settings.imports.verify_offsets_hint")}
                      disabled={locked("queue.verify_article_offsets")}
                      checked={draft.queue.verify_article_offsets}
                      onChange={(verify_article_offsets) => patch("queue", { verify_article_offsets })}
                    />
                    <Field
                      id="queue-nzb-user-agent"
                      layout="row"
                      label={label(t("settings.imports.user_agent"), "queue.nzb_user_agent")}
                      hint={t("settings.imports.user_agent_hint")}
                    >
                      <Select
                        disabled={locked("queue.nzb_user_agent")}
                        value={draft.queue.nzb_user_agent}
                        onValueChange={(v) => patch("queue", { nzb_user_agent: v as Doc["queue"]["nzb_user_agent"] })}
                      >
                        <SelectTrigger id="queue-nzb-user-agent" className="w-full">
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          {/* Product names stay the same in every language. i18next-instrument-ignore-next-line */}
                          <SelectItem value="sabnzbd">SABnzbd</SelectItem>
                          {/* Product names stay the same in every language. i18next-instrument-ignore-next-line */}
                          <SelectItem value="infinidysk">infinidysk</SelectItem>
                        </SelectContent>
                      </Select>
                    </Field>
                    <Field
                      id="queue-history"
                      layout="row"
                      label={label(t("settings.imports.history"), "queue.history_retention_days")}
                      hint={
                        <>
                          {t("settings.imports.history_hint", { max: 3650 })}
                          {historyDays == null && (
                            <span className="text-warning-text mt-1 block">
                              <Trans
                                i18nKey="settings.imports.history_unlimited"
                                components={{ settings_link: <Link to="/settings/maintenance" className={inlineLink} /> }}
                              />
                            </span>
                          )}
                        </>
                      }
                    >
                      <div className="flex flex-wrap items-center gap-4">
                        <NumberInput
                          id="queue-history"
                          className="w-24"
                          min={1}
                          max={3650}
                          disabled={locked("queue.history_retention_days") || historyDays == null}
                          value={historyDays ?? NaN}
                          onChange={(history_retention_days) => patch("queue", { history_retention_days })}
                        />
                        <Label>
                          <Checkbox
                            checked={historyDays == null}
                            disabled={locked("queue.history_retention_days")}
                            onCheckedChange={(never) => setNeverExpire(never === true)}
                          />
                          {t("settings.imports.history_never")}
                        </Label>
                      </div>
                    </Field>
                    <Field
                      id="queue-retention"
                      layout="row"
                      label={label(t("settings.imports.retention"), "queue.nzb_retention_days")}
                      aside={<InfoTip label={t("settings.imports.retention_about")}>{t("settings.imports.nzb_reuse")}</InfoTip>}
                      hint={t("settings.imports.nzb_lifetime")}
                    >
                      <NumberInput
                        id="queue-retention"
                        className="w-28"
                        min={0}
                        max={3650}
                        disabled={locked("queue.nzb_retention_days")}
                        value={draft.queue.nzb_retention_days}
                        onChange={(nzb_retention_days) => patch("queue", { nzb_retention_days })}
                      />
                    </Field>
                  </SettingsPanel>
                </AdvancedSettings>
              </Section>
            )}

            {category.slug === "health" && (
              <Section category={category}>
                <SettingsPanel title={t("settings.health.checks")}>
                  <Toggle
                    id="health-enabled"
                    label={label(t("settings.health.routine"), "health.enabled")}
                    hint={t("settings.health.routine_hint")}
                    disabled={locked("health.enabled")}
                    checked={draft.health.enabled}
                    onChange={(enabled) => patch("health", { enabled })}
                  />
                  <Toggle
                    id="health-media"
                    label={label(t("settings.health.media"), "health.media_probe")}
                    aside={<InfoTip label={t("settings.health.media_about")}>{t("settings.health.media_tip")}</InfoTip>}
                    hint={t("settings.health.media_hint")}
                    disabled={locked("health.media_probe")}
                    checked={draft.health.media_probe}
                    onChange={(media_probe) => patch("health", { media_probe })}
                  />
                </SettingsPanel>
                <SettingsPanel title={t("settings.health.repair")}>
                  <Toggle
                    id="health-repair"
                    label={label(t("settings.health.auto_repair"), "health.auto_repair")}
                    hint={t("settings.health.auto_repair_hint")}
                    disabled={locked("health.auto_repair")}
                    checked={draft.health.auto_repair}
                    onChange={(auto_repair) => patch("health", { auto_repair })}
                  />
                  {draft.health.auto_repair && (
                    <Field
                      id="health-unowned"
                      label={label(t("settings.health.unowned"), "health.unowned_action")}
                      hint={t("settings.health.unowned_hint")}
                    >
                      <Select
                        disabled={locked("health.unowned_action")}
                        value={draft.health.unowned_action}
                        onValueChange={(v) => patch("health", { unowned_action: v as Doc["health"]["unowned_action"] })}
                      >
                        <SelectTrigger id="health-unowned" className="min-h-8 w-full py-1 text-left whitespace-normal data-[size=default]:h-auto *:data-[slot=select-value]:line-clamp-none">
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          <SelectItem value="delete">{t("settings.health.unowned_delete")}</SelectItem>
                          <SelectItem value="action_needed">{t("settings.health.unowned_keep")}</SelectItem>
                        </SelectContent>
                      </Select>
                    </Field>
                  )}
                  <Toggle
                    id="health-tolerance"
                    label={label(t("settings.health.tolerance"), "health.degraded_tolerance")}
                    hint={t("settings.health.tolerance_hint")}
                    disabled={locked("health.degraded_tolerance")}
                    checked={draft.health.degraded_tolerance}
                    onChange={(degraded_tolerance) => patch("health", { degraded_tolerance })}
                  />
                </SettingsPanel>
                <AdvancedSettings
                  summary={t("settings.health.advanced")}
                  fields={{
                    "health-percent": advanced("health", "check_percent"),
                    "health-par2": advanced("health", "par2_repair"),
                  }}
                >
                  <SettingsPanel>
                    <Field
                      id="health-percent"
                      layout="row"
                      label={
                        <span className="flex w-full flex-wrap items-center justify-between gap-2">
                          {label(t("settings.health.sample"), "health.check_percent")}
                          <span className="font-mono tabular-nums">
                            {draft.health.check_percent === 100 ? t("settings.every_segment") : pct(draft.health.check_percent)}
                          </span>
                        </span>
                      }
                      hint={t("settings.health.sample_cost")}
                    >
                      <Slider
                        id="health-percent"
                        aria-label={t("settings.health.sample")}
                        aria-valuetext={draft.health.check_percent === 100 ? t("settings.every_segment") : pct(draft.health.check_percent)}
                        min={5}
                        max={100}
                        step={5}
                        disabled={locked("health.check_percent")}
                        value={[draft.health.check_percent]}
                        onValueChange={([check_percent]) => patch("health", { check_percent })}
                      />
                    </Field>
                    <div>
                      <Toggle
                        id="health-par2"
                        label={label(t("settings.health.par2"), "health.par2_repair")}
                        hint={
                          <>
                            {t("settings.health.par2_cost")}
                            {bucketView === "link" && (
                              <span className="my-1 block">
                                <Trans
                                  i18nKey="settings.health.par2_storage"
                                  components={{ settings_link: <Link className={inlineLink} to="/settings/experiments" /> }}
                                />
                              </span>
                            )}
                          </>
                        }
                        disabled={locked("health.par2_repair")}
                        checked={draft.health.par2_repair}
                        onChange={(par2_repair) => patch("health", { par2_repair })}
                      />
                      <HowItWorks label={t("settings.health.par2_how")}>
                        <li>{t("settings.health.par2_imports")}</li>
                        <li>{t("settings.health.par2_library")}</li>
                        <li>{t("settings.health.par2_limits")}</li>
                        <li>{t("settings.health.par2_saved")}</li>
                      </HowItWorks>
                    </div>
                  </SettingsPanel>
                </AdvancedSettings>
                {bucketView === "settings" && (
                  <BucketSettings
                    view={view}
                    draft={draft.par2_bucket}
                    gate={bucket}
                    check={bucketCheck}
                    locked={locked}
                    dirty={dirty}
                    saveError={(path) => fieldError(path)}
                    testRef={bucketTest}
                    onChange={(value) => patch("par2_bucket", value)}
                  />
                )}
              </Section>
            )}

            {category.slug === "backups" && (
              <BackupsPanel
                title={t(categoryTitles[category.slug])}
                description={t(categoryDescriptions[category.slug])}
                value={draft.maintenance}
                locked={locked}
                onChange={(maintenance) => setDraft((d) => (d ? { ...d, maintenance } : d))}
              />
            )}

            {category.slug === "maintenance" && (
              <Section category={category}>
                <MaintenancePanel
                  value={draft.maintenance}
                  locked={locked}
                  invalid={invalid}
                  // Until the end of a save is known, neither is what the server holds, so the jobs wait then too,
                  // also after Discard.
                  unreadScopeDirty={
                    saving ||
                    unread ||
                    draft.maintenance.unread_days !== saved.maintenance.unread_days ||
                    !same(draft.maintenance.unread_categories, saved.maintenance.unread_categories)
                  }
                  recoveryBudgetDirty={saving || unread || draft.maintenance.recovery_download_mb !== saved.maintenance.recovery_download_mb}
                  onChange={(maintenance) => setDraft((d) => (d ? { ...d, maintenance } : d))}
                />
              </Section>
            )}

            {category.slug === "experiments" && (
              <Section category={category}>
                <Alert>
                  <TriangleAlert className="text-warning-text" />
                  <AlertDescription>{t("settings.experiments.unfinished_warning")}</AlertDescription>
                </Alert>
                <SettingsPanel>
                  {view.experiments.map((e) => {
                    const forced = view.env_experiments.includes(e.name);
                    return (
                      <Toggle
                        key={e.name}
                        id={`experiment-${e.name}`}
                        label={
                          <>
                            {/* Experiment titles and descriptions come from the server. */}
                            <span lang="en">{e.title}</span>
                            <Locked locked={forced || locked("experiments")} />
                          </>
                        }
                        hint={<span lang="en">{e.description}</span>}
                        disabled={forced || locked("experiments")}
                        checked={forced || draft.experiments.includes(e.name)}
                        onChange={(on) =>
                          setDraft((d) =>
                            d
                              ? {
                                  ...d,
                                  // Catalog order, so switching one off and on again leaves nothing to save.
                                  experiments: view.experiments
                                    .map((x) => x.name)
                                    .filter((n) => (n === e.name ? on : d.experiments.includes(n))),
                                }
                              : d,
                          )
                        }
                      />
                    );
                  })}
                </SettingsPanel>
              </Section>
            )}

            {category.slug === "webdav" && (
              <Section category={category}>
                <SettingsPanel title={t("settings.webdav.connection")}>
                  <CopyField
                    id="dav-address"
                    label={t("settings.webdav.address")}
                    copyLabel={t("settings.webdav.address_copy")}
                    value={address.href}
                    long
                    hint={addressHint}
                  />
                  <Field id="dav-user" layout="row" label={label(t("settings.webdav.user"), "webdav.user")} error={fieldError("webdav.user")}>
                    <Input
                      id="dav-user"
                      required
                      autoComplete="off"
                      disabled={locked("webdav.user")}
                      value={draft.webdav.user}
                      onChange={(e) => patch("webdav", { user: e.target.value })}
                    />
                  </Field>
                  <SecretField
                    {...secrets}
                    id="dav-password"
                    label={t("settings.webdav.password")}
                    copyLabel={t("settings.webdav.password_copy")}
                    value={draft.webdav.password}
                    saved={saved.webdav.password}
                    locked={locked("webdav.password")}
                    onChange={(password) => patch("webdav", { password })}
                  />
                </SettingsPanel>
                <SettingsPanel title={t("settings.webdav.links")}>
                  <SecretField
                    {...secrets}
                    id="dav-download-key"
                    label={t("settings.webdav.download_key")}
                    copyLabel={t("settings.webdav.download_key_copy")}
                    value={draft.webdav.download_key}
                    saved={saved.webdav.download_key}
                    locked={locked("webdav.download_key")}
                    generate
                    reveal={{ path: "webdav.download_key", label: t("settings.webdav.download_key_reveal"), hide: t("settings.webdav.download_key_hide") }}
                    hint={t("settings.webdav.download_key_hint")}
                    onChange={(download_key) => patch("webdav", { download_key })}
                  />
                </SettingsPanel>
                <SettingsPanel title={t("settings.webdav.rclone")}>
                  <Toggle
                    id="rclone-rc-enabled"
                    label={label(t("settings.webdav.rclone_notify"), "rclone_rc.enabled")}
                    hint={t("settings.webdav.rclone_notify_hint")}
                    disabled={locked("rclone_rc.enabled")}
                    checked={draft.rclone_rc.enabled}
                    onChange={(enabled) => patch("rclone_rc", { enabled })}
                  />
                  {/* Saving checks the URL even when off, so a rejected one stays editable. */}
                  {(draft.rclone_rc.enabled || rejected("rclone_rc.url")) && (
                    <Field id="rclone-rc-url" label={label(t("settings.webdav.rc_url"), "rclone_rc.url")} error={fieldError("rclone_rc.url")}>
                      <Input
                        id="rclone-rc-url"
                        type="url"
                        required={draft.rclone_rc.enabled}
                        autoComplete="off"
                        // An example address. i18next-instrument-ignore-next-line
                        placeholder="https://rclone.example:5572/"
                        disabled={locked("rclone_rc.url")}
                        value={draft.rclone_rc.url}
                        onChange={(e) => patch("rclone_rc", { url: e.target.value })}
                      />
                    </Field>
                  )}
                  {draft.rclone_rc.enabled && (
                    <>
                      <Field id="rclone-rc-fs" layout="row" label={label(t("settings.webdav.rc_fs"), "rclone_rc.fs")} error={fieldError("rclone_rc.fs")}>
                        <Input
                          id="rclone-rc-fs"
                          autoComplete="off"
                          // An example rclone remote name. i18next-instrument-ignore-next-line
                          placeholder="library:"
                          disabled={locked("rclone_rc.fs")}
                          value={draft.rclone_rc.fs}
                          onChange={(e) => patch("rclone_rc", { fs: e.target.value })}
                        />
                      </Field>
                      <Field id="rclone-rc-user" layout="row" label={label(t("settings.webdav.rc_user"), "rclone_rc.user")} error={fieldError("rclone_rc.user")}>
                        <Input
                          id="rclone-rc-user"
                          autoComplete="off"
                          disabled={locked("rclone_rc.user")}
                          value={draft.rclone_rc.user}
                          onChange={(e) => patch("rclone_rc", { user: e.target.value })}
                        />
                      </Field>
                      <SecretField
                        {...secrets}
                        id="rclone-rc-password"
                        label={t("settings.webdav.rc_password")}
                        copyLabel={t("settings.webdav.rc_password_copy")}
                        value={draft.rclone_rc.password}
                        saved={saved.rclone_rc.password}
                        locked={locked("rclone_rc.password")}
                        noAutofill
                        error={fieldError("rclone_rc.password")}
                        clear={t("settings.webdav.clear_password")}
                        onChange={(password) => patch("rclone_rc", { password })}
                      />
                    </>
                  )}
                </SettingsPanel>
                <AdvancedSettings
                  summary={t("settings.webdav.advanced")}
                  fields={{ "dav-client-delete": advanced("webdav", "client_delete") }}
                >
                  <SettingsPanel>
                    <div>
                      <Toggle
                        id="dav-client-delete"
                        label={
                          <span className="flex flex-wrap items-center gap-y-1 leading-snug">
                            {label(t("settings.webdav.client_delete"), "webdav.client_delete")}
                          </span>
                        }
                        hint={t("settings.webdav.client_delete_hint")}
                        disabled={locked("webdav.client_delete")}
                        checked={draft.webdav.client_delete}
                        onChange={(client_delete) => patch("webdav", { client_delete })}
                      />
                      <HowItWorks label={t("settings.webdav.client_delete_how")}>
                        <li>
                          <Trans i18nKey="settings.webdav.client_delete_scope" components={{ code: <code /> }} />
                        </li>
                        <li>{t("settings.webdav.client_delete_limits")}</li>
                        <li>{t("settings.webdav.client_delete_history")}</li>
                      </HowItWorks>
                    </div>
                  </SettingsPanel>
                </AdvancedSettings>
              </Section>
            )}

            {category.slug === "mount" && (
              <Section category={category}>
                <SettingsPanel>
                  {status && (
                    <div className="space-y-0.5">
                      <Status tone={!status.mount.enabled ? "muted" : status.mount.mounted ? "success" : "warning"}>
                        <span className="font-medium">
                          {!status.mount.enabled
                            ? t("settings.mount.status_off")
                            : status.mount.mounted
                              ? t("settings.mount.status_mounted")
                              : t("settings.mount.status_unmounted")}
                        </span>
                      </Status>
                      {status.mount.reason && (
                        <p lang="en" className="text-muted-foreground text-xs">
                          {status.mount.reason}
                        </p>
                      )}
                    </div>
                  )}
                  <Toggle
                    id="mount-fuse"
                    label={label(t("settings.mount.fuse"), "mount.fuse")}
                    hint={
                      <>
                        {t("settings.mount.fuse_hint")}
                        <span className="mt-1 block">
                          <Trans
                            i18nKey="settings.mount.fuse_deletions"
                            components={{ settings_link: <Link to="/settings/webdav#dav-client-delete" className={inlineLink} /> }}
                          />
                        </span>
                      </>
                    }
                    disabled={locked("mount.fuse")}
                    checked={draft.mount.fuse}
                    onChange={(fuse) => patch("mount", { fuse })}
                  />
                  <Field
                    id="mount-dir"
                    label={label(t("settings.mount.dir"), "mount.dir")}
                    hint={t("settings.mount.dir_hint")}
                    error={fieldError("mount.dir")}
                  >
                    <PreviewedInput
                      id="mount-dir"
                      saved={saved.mount.dir}
                      locked={locked("mount.dir")}
                      onPreview={(mount_dir) => previewChange({ mount_dir })}
                    />
                  </Field>
                </SettingsPanel>
                <AdvancedSettings
                  summary={t("settings.mount.advanced")}
                  fields={{
                    "mount-epoch-times": advanced("mount", "epoch_times"),
                  }}
                >
                  <SettingsPanel>
                    <Toggle
                      id="mount-epoch-times"
                      label={label(t("settings.mount.epoch"), "mount.epoch_times")}
                      hint={<Trans i18nKey="settings.mount.epoch_hint" components={{ code: <code /> }} />}
                      disabled={locked("mount.epoch_times")}
                      checked={draft.mount.epoch_times}
                      onChange={(epoch_times) => patch("mount", { epoch_times })}
                    />
                  </SettingsPanel>
                </AdvancedSettings>
              </Section>
            )}

            {category.slug === "performance" && (
              <Section category={category}>
                <PerformanceSettings
                  value={draft.performance}
                  saved={saved.performance}
                  saving={saving}
                  unconfirmed={unconfirmed}
                  locked={locked}
                  invalid={invalid}
                  onChange={(performance) => setDraft((d) => (d ? { ...d, performance } : d))}
                  limit={draft.network.download_limit_mb_per_s ?? null}
                  onLimit={(download_limit_mb_per_s) => patch("network", { download_limit_mb_per_s })}
                />
              </Section>
            )}

            {category.slug === "access" && (
              <Section category={category}>
                <SettingsPanel title={t("settings.access.sign_in")}>
                  <div className="@container space-y-3">
                    <Label>{label(t("settings.access.mode.label"), "auth.mode")}</Label>
                    <OptionCards
                      label={t("settings.access.mode.label")}
                      value={draft.auth.mode}
                      disabled={locked("auth.mode")}
                      onChange={(mode) => patch("auth", { mode })}
                      options={[
                        {
                          value: "required",
                          title: t("settings.access.mode.required"),
                          description: t("settings.access.mode.required_description"),
                        },
                        {
                          value: "local",
                          title: t("settings.access.mode.local"),
                          description: t("settings.access.mode.local_description"),
                        },
                        {
                          value: "disabled",
                          title: t("settings.access.mode.disabled"),
                          description: t("settings.access.mode.disabled_description"),
                        },
                      ]}
                    />
                    {draft.auth.mode === "disabled" && (
                      <Alert>
                        <TriangleAlert className="text-warning-text" />
                        <AlertDescription>{t("settings.access.mode.disabled_warning")}</AlertDescription>
                      </Alert>
                    )}
                  </div>
                  <Password />
                </SettingsPanel>
                <SettingsPanel title={t("settings.access.sso.panel")}>
                  <Field
                    id="oidc-display-name"
                    label={label(t("settings.access.sso.display_name"), "auth.oidc.display_name")}
                    hint={t("settings.access.sso.display_name_hint")}
                    error={fieldError("auth.oidc.display_name")}
                  >
                    <Input
                      id="oidc-display-name"
                      autoComplete="off"
                      // The default display name, an abbreviation. i18next-instrument-ignore-next-line
                      placeholder="SSO"
                      disabled={locked("auth.oidc.display_name")}
                      value={draft.auth.oidc.display_name}
                      onChange={(e) => oidc({ display_name: e.target.value })}
                    />
                  </Field>
                  <Field
                    id="oidc-issuer"
                    label={label(t("settings.access.sso.issuer"), "auth.oidc.issuer")}
                    aside={<InfoTip label={t("settings.access.sso.issuer_about")}>{t("settings.access.sso.issuer_tip")}</InfoTip>}
                    hint={t("settings.access.sso.issuer_hint")}
                    error={fieldError("auth.oidc.issuer")}
                  >
                    <Input
                      id="oidc-issuer"
                      type="url"
                      className="font-mono"
                      disabled={locked("auth.oidc.issuer")}
                      value={draft.auth.oidc.issuer}
                      onChange={(e) => oidc({ issuer: e.target.value })}
                    />
                  </Field>
                  <Field id="oidc-client-id" label={label(t("settings.access.sso.client_id"), "auth.oidc.client_id")} error={fieldError("auth.oidc.client_id")}>
                    <Input
                      id="oidc-client-id"
                      autoComplete="off"
                      disabled={locked("auth.oidc.client_id")}
                      value={draft.auth.oidc.client_id}
                      onChange={(e) => oidc({ client_id: e.target.value })}
                    />
                  </Field>
                  <SecretField
                    {...secrets}
                    id="oidc-client-secret"
                    label={t("settings.access.sso.client_secret")}
                    copyLabel={t("settings.access.sso.client_secret_copy")}
                    value={draft.auth.oidc.client_secret}
                    // Emptied, it stays empty and the server refuses the save: bringing the stored secret back could
                    // send it to a new issuer.
                    saved=""
                    clear={t("settings.access.sso.client_secret_clear")}
                    locked={locked("auth.oidc.client_secret")}
                    noAutofill
                    error={fieldError("auth.oidc.client_secret", "auth.oidc.issuer")}
                    onChange={(client_secret) => oidc({ client_secret })}
                  />
                  <Field
                    id="oidc-redirect-uri"
                    label={label(t("settings.access.sso.redirect_uri"), "auth.oidc.redirect_uri")}
                    hint={
                      <Trans i18nKey="settings.access.sso.redirect_uri_hint" values={{ callback }} components={{ code: <code /> }} />
                    }
                    error={fieldError("auth.oidc.redirect_uri")}
                  >
                    <Input
                      id="oidc-redirect-uri"
                      type="url"
                      className="font-mono"
                      placeholder={callback}
                      disabled={locked("auth.oidc.redirect_uri")}
                      value={draft.auth.oidc.redirect_uri}
                      onChange={(e) => oidc({ redirect_uri: e.target.value })}
                    />
                  </Field>
                  {auth.data?.account && (
                    <div className="space-y-2">
                      <Toggle
                        id="local-login"
                        label={label(t("settings.access.local_login.label"), "auth.local_login")}
                        hint={
                          !ssoSaved
                            ? t("settings.access.local_login.sso_off")
                            : saved.auth.local_login && draft.auth.local_login && !proven
                              ? t("settings.access.local_login.unproven")
                              : t("settings.access.local_login.off")
                        }
                        checked={draft.auth.local_login || !ssoSaved}
                        disabled={
                          locked("auth.local_login") || !ssoSaved || (saved.auth.local_login && draft.auth.local_login && !proven)
                        }
                        onChange={(local_login) => patch("auth", { local_login })}
                      />
                      {passwordOffRefusal && <p className="text-destructive text-xs">{passwordOffRefusal}</p>}
                    </div>
                  )}
                  <AdvancedSettings
                    summary={t("settings.access.sso.advanced")}
                    fields={{
                      "oidc-scopes": advanced("auth.oidc", "scopes"),
                      "oidc-username-claim": advanced("auth.oidc", "username_claim"),
                    }}
                  >
                    <Field id="oidc-scopes" label={label(t("settings.access.sso.scopes"), "auth.oidc.scopes")} hint={t("settings.access.sso.scopes_hint")}>
                      <Input
                        id="oidc-scopes"
                        className="font-mono"
                        placeholder={defaults.scopes}
                        disabled={locked("auth.oidc.scopes")}
                        value={draft.auth.oidc.scopes}
                        onChange={(e) => oidc({ scopes: e.target.value })}
                      />
                    </Field>
                    <Field
                      id="oidc-username-claim"
                      label={label(t("settings.access.sso.username_claim"), "auth.oidc.username_claim")}
                      hint={t("settings.access.sso.username_claim_effect")}
                    >
                      <Input
                        id="oidc-username-claim"
                        className="font-mono"
                        disabled={locked("auth.oidc.username_claim")}
                        value={draft.auth.oidc.username_claim}
                        onChange={(e) => oidc({ username_claim: e.target.value })}
                      />
                    </Field>
                  </AdvancedSettings>
                </SettingsPanel>
                <SettingsPanel title={t("settings.access.api.panel")}>
                  <SecretField
                    {...secrets}
                    id="admin-key"
                    label={t("settings.access.api.key")}
                    copyLabel={t("settings.access.api.key_copy")}
                    value={draft.auth.api_key}
                    saved={saved.auth.api_key}
                    locked={locked("auth.api_key")}
                    generate
                    reveal={{ path: "auth.api_key", label: t("settings.access.api.key_reveal"), hide: t("settings.access.api.key_hide") }}
                    hint={t("settings.access.api.key_hint")}
                    onChange={(api_key) => patch("auth", { api_key })}
                  />
                  <ApiReference browser={status?.api_docs} />
                  <Toggle
                    id="prometheus"
                    label={label(t("settings.access.prometheus"), "metrics.prometheus")}
                    hint={<Trans i18nKey="settings.access.prometheus_hint" components={{ code: <code /> }} />}
                    disabled={locked("metrics.prometheus")}
                    checked={draft.metrics.prometheus}
                    onChange={(prometheus) => patch("metrics", { prometheus })}
                  />
                </SettingsPanel>
              </Section>
            )}

            {category.slug === "network" && (
              <Section category={category}>
                <SettingsPanel>
                  <Field
                    id="public-url"
                    label={label(t("settings.network.public_url"), "network.public_url")}
                    aside={<InfoTip label={t("settings.network.public_url_about")}>{t("settings.network.public_url_tip")}</InfoTip>}
                    hint={t("settings.network.public_url_hint")}
                    error={fieldError("network.public_url")}
                  >
                    {saved.imports.strategy === "strm" ? (
                      <PreviewedInput
                        id="public-url"
                        saved={saved.network.public_url}
                        locked={locked("network.public_url")}
                        // An example address. i18next-instrument-ignore-next-line
                        placeholder="https://infinidysk.example.com"
                        onPreview={(public_url) => previewChange({ public_url })}
                      />
                    ) : (
                      <Input
                        id="public-url"
                        type="url"
                        className="font-mono"
                        // An example address. i18next-instrument-ignore-next-line
                        placeholder="https://infinidysk.example.com"
                        pattern="https?://.+"
                        disabled={locked("network.public_url")}
                        value={draft.network.public_url}
                        onChange={(e) => patch("network", { public_url: e.target.value })}
                      />
                    )}
                  </Field>
                  <Field
                    label={label(t("settings.network.proxies"), "network.trusted_proxies")}
                    aside={<InfoTip label={t("settings.network.proxies_about")}>{t("settings.network.proxies_tip")}</InfoTip>}
                    hint={<Trans i18nKey="settings.network.proxies_hint" components={{ code: <code /> }} />}
                    error={fieldError("network.trusted_proxies")}
                  >
                    <TextList
                      value={draft.network.trusted_proxies}
                      locked={locked("network.trusted_proxies")}
                      onChange={(trusted_proxies) => patch("network", { trusted_proxies })}
                      item={(n) => t("settings.network.proxies_item", { index: n })}
                      remove={(n) => t("settings.network.proxies_remove", { index: n })}
                      add={t("settings.network.proxies_add")}
                      // An address range is the same in every language. i18next-instrument-ignore-next-line
                      placeholder="172.18.0.0/16"
                      empty={t("settings.network.proxies_empty")}
                    />
                  </Field>
                </SettingsPanel>
                <SettingsPanel title={t("settings.network.updates")}>
                  <Toggle
                    id="update-check"
                    label={label(t("settings.network.update_check"), "update.check")}
                    hint={<Trans i18nKey="settings.network.update_check_hint" components={{ code: <code /> }} />}
                    disabled={locked("update.check")}
                    checked={draft.update.check}
                    onChange={(check) => patch("update", { check })}
                  />
                </SettingsPanel>
              </Section>
            )}
          </form>
        </div>
      </div>
      <PreviewDialog request={preview} onClose={() => setPreview(null)} />
      <ConfirmDialog
        open={shortenHistory}
        onOpenChange={setShortenHistory}
        title={t("settings.imports.shorten_title")}
        message={t("settings.imports.shorten_message", { count: historyDays ?? defaults.history_retention_days })}
        confirm={t("settings.imports.shorten_confirm")}
        onConfirm={send}
      />
      <ConfirmDialog
        open={bucketOff}
        onOpenChange={setBucketOff}
        variant="default"
        title={t("settings.par2_bucket.off.title")}
        message={
          bucketEstimate.isFetching || bucketEstimate.isError
            ? t("settings.par2_bucket.off.unknown")
            : bucketOffMessage(t, bucketEstimate.data, false) ?? t("settings.par2_bucket.off.unknown")
        }
        confirm={t("settings.par2_bucket.off.confirm")}
        onConfirm={send}
      />
      <DiscardDialog
        open={blocker.state === "blocked"}
        description={t(categoryDiscards[category.slug])}
        onKeep={() => blocker.reset?.()}
        onDiscard={() => {
          discard();
          blocker.proceed?.();
        }}
      />

      {(dirty || save.isError) && (
        // On phones the message takes its own row above the buttons, instead of a narrow column beside them.
        <div ref={reserveSaveBar} className="bg-background/90 sticky bottom-0 -mx-4 mt-8 flex flex-wrap items-center justify-end gap-2 border-t px-4 py-3 backdrop-blur lg:-mx-8 lg:px-8">
          {save.isError || (refused && dirty) ? (
            <p role="alert" className="text-destructive flex min-w-0 basis-full items-start gap-2 break-words sm:basis-0 sm:grow">
              <CircleAlert className="mt-0.5 size-4 shrink-0" />
              {save.isError ? (
                // A stale page gets this page's own translated message; any other failure is server or browser text.
                <span lang={save.error instanceof StaleSettings ? undefined : "en"}>{save.error.message}</span>
              ) : (
                t(refusedMessages[previewKind(refused!)])
              )}
            </p>
          ) : (
            <span className="text-muted-foreground basis-full sm:basis-0 sm:grow">
              {bucket.blocked ? t("settings.par2_bucket.test.needed") : t("settings.save.unsaved")}
            </span>
          )}
          <Button
            type="button"
            variant="outline"
            // After a failed save there may be nothing to discard but the error.
            disabled={!(dirty || save.isError) || save.isPending}
            onClick={() => {
              discard();
              focusSectionTitle();
            }}
          >
            {t("settings.save.discard")}
          </Button>
          <Button
            ref={saveButton}
            form="settings"
            // Not `disabled`: focus would leave the button while a save runs, and after one that failed.
            aria-disabled={!dirty || save.isPending}
            className="aria-disabled:opacity-50"
          >
            {save.isPending && <Loader2 className="animate-spin" />}
            {save.isPending ? t("settings.save.saving") : t("settings.save.save")}
          </Button>
        </div>
      )}
    </>
  );
}

function Password() {
  const { t } = useTranslation();
  const client = useQueryClient();
  const auth = useAuth();
  const [open, setOpen] = useState(false);
  const [current, setCurrent] = useState("");
  const [password, setPassword] = useState("");
  const change = useMutation({
    mutationFn: () => body(api.PUT("/api/v1/auth/password", { body: { current_password: current, password } })),
    onSuccess: () => {
      close();
      toast.success(t("settings.access.password.changed"));
      void client.invalidateQueries({ queryKey: ["auth"] });
    },
  });
  const close = () => {
    setOpen(false);
    setCurrent("");
    setPassword("");
    change.reset();
  };
  const guard = useDiscardGuard(!!(current || password), close);
  if (!auth.data?.account) {
    return (
      <p className="text-muted-foreground text-xs">
        {auth.data?.sso ? t("settings.access.password.no_account_sso") : t("settings.access.password.no_account")}
      </p>
    );
  }
  return (
    <div className="flex items-start justify-between gap-4">
      <div>
        <p className="text-sm font-medium">{t("settings.access.password.label")}</p>
        <p className="text-muted-foreground mt-1 text-xs">{t("settings.access.password.hint")}</p>
      </div>
      <Button type="button" variant="outline" onClick={() => setOpen(true)}>
        {t("settings.access.password.change")}
      </Button>
      <Dialog open={open} onOpenChange={(next) => !next && guard.requestClose()}>
        <DialogContent>
          {/* The dialog renders inside the settings form in React's tree; stop the submit from reaching it. */}
          <form
            className="grid gap-4"
            onSubmit={(e) => {
              e.preventDefault();
              e.stopPropagation();
              change.mutate();
            }}
          >
            <DialogHeader>
              <DialogTitle>{t("settings.access.password.change")}</DialogTitle>
              <DialogDescription>{t("settings.access.password.dialog_description")}</DialogDescription>
            </DialogHeader>
            <Field id="current-password" label={t("settings.access.password.current")}>
              <Input
                id="current-password"
                type="password"
                autoComplete="current-password"
                required
                value={current}
                onChange={(e) => setCurrent(e.target.value)}
              />
            </Field>
            <Field id="new-password" label={t("settings.access.password.new")} hint={t("settings.access.password.new_hint")}>
              <Input
                id="new-password"
                type="password"
                autoComplete="new-password"
                minLength={8}
                required
                value={password}
                onChange={(e) => setPassword(e.target.value)}
              />
            </Field>
            {change.isError && <Failure error={change.error} />}
            <DialogFooter>
              <Button type="button" variant="outline" onClick={guard.requestClose}>
                {t("common.cancel")}
              </Button>
              <Button disabled={change.isPending}>
                {change.isPending && <Loader2 className="animate-spin" />}
                {t("settings.access.password.change")}
              </Button>
            </DialogFooter>
          </form>
        </DialogContent>
      </Dialog>
      {guard.dialog}
    </div>
  );
}
