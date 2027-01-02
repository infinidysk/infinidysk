import { type ComponentProps, createContext, type ReactNode, type Ref, useContext, useEffect, useId, useRef, useState } from "react";
import { Trans, useTranslation } from "react-i18next";
import type { UseQueryResult } from "@tanstack/react-query";
import { useLocation } from "react-router";
import { ChevronLeft, ChevronRight, CircleAlert, Ellipsis, Glasses, Info, Loader2, Plus, RefreshCw, RotateCcw, Trash2, TriangleAlert } from "lucide-react";
import { RadioGroup } from "radix-ui";
import { cn } from "@/lib/utils";
import { FieldContext } from "@/lib/field";
import { Alert, AlertDescription } from "@/components/ui/alert";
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
import { Collapsible, CollapsibleContent, CollapsibleTrigger } from "@/components/ui/collapsible";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Sheet, SheetContent, SheetDescription, SheetFooter, SheetHeader, SheetTitle } from "@/components/ui/sheet";
import { Skeleton } from "@/components/ui/skeleton";
import { Switch } from "@/components/ui/switch";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { HttpError, type Schemas } from "./api/client";
import { useConnection, useExpectedRestart, useOnline } from "./connection";
import { lastTime } from "./format";
import type { MessageKey } from "./i18n";
import { StaleSettings, useSettings } from "./settings";

export const inlineLink = "hover:text-foreground relative underline underline-offset-4 after:absolute after:-inset-y-1 after:inset-x-0";

/** Sets the browser title, most specific part first, and restores the previous one on unmount. */
export function useTitle(...parts: (string | undefined)[]) {
  const title = [...parts.filter(Boolean), "infinidysk"].join(" | ");
  useEffect(() => {
    const previous = document.title;
    document.title = title;
    return () => {
      document.title = previous;
    };
  }, [title]);
}

/** `tab` overrides the browser title parts, which default to the page title. */
export function PageHeader({
  title,
  description,
  tab,
  children,
}: {
  title: string;
  description?: string;
  tab?: (string | undefined)[];
  children?: ReactNode;
}) {
  useTitle(...(tab ?? [title]));
  return (
    <header className="mb-6 flex flex-wrap items-end justify-between gap-3">
      <div className="min-w-0">
        <h1 className="text-xl font-medium tracking-tight break-words">{title}</h1>
        {description && <p className="text-muted-foreground mt-1 text-pretty break-words">{description}</p>}
      </div>
      {children && <div className="flex max-w-full min-w-0 flex-wrap items-center gap-2">{children}</div>}
    </header>
  );
}

export function Loading() {
  return (
    <div className="space-y-2" aria-busy="true">
      <Skeleton className="h-9 w-full" />
      <Skeleton className="h-9 w-full" />
      <Skeleton className="h-9 w-2/3" />
    </div>
  );
}

export function Failure({ error, className }: { error: Error; className?: string }) {
  return (
    <Alert variant="destructive" className={className}>
      <CircleAlert />
      {/* Server messages are English whatever the UI language; messages built in the browser are translated. */}
      <AlertDescription lang={error instanceof HttpError && error.server ? "en" : undefined} className="break-words">
        {error.message}
      </AlertDescription>
    </Alert>
  );
}

/** The `ref` of a button that can go away while it has the focus. The focus then moves to the page instead of getting lost. */
export const keepFocus = (button: HTMLElement | null) => () => {
  if (button !== document.activeElement) return;
  requestAnimationFrame(() => {
    if (document.activeElement === document.body) document.getElementById("main")?.focus({ preventScroll: true });
  });
};

/** One read, or several that fill the same place and share one notice. */
type Reads = UseQueryResult<unknown> | UseQueryResult<unknown>[];
const each = (reads: Reads) => (Array.isArray(reads) ? reads : [reads]);

/** "Try again" for reads that failed. It keeps the focus while they run, and hands it on when it goes away. */
export function TryAgain({ query, size = "xs" }: { query: Reads; size?: "xs" | "sm" }) {
  const { t } = useTranslation();
  // Since the click, not while anything loads: a read that asks every few seconds would make the button flicker.
  const [trying, setTrying] = useState(false);
  return (
    <Button
      ref={keepFocus}
      type="button"
      size={size}
      variant="outline"
      aria-disabled={trying || undefined}
      className="aria-disabled:opacity-50"
      onClick={() => {
        if (trying) return;
        setTrying(true);
        // Not one that never ran, because nothing needs it. One that runs already is joined.
        const wanted = each(query).filter((read) => read.isFetched);
        void Promise.all(wanted.map((read) => read.refetch({ cancelRefetch: false }))).then(() => setTrying(false));
      }}
    >
      {trying ? <Loader2 className="animate-spin" /> : <RefreshCw />} {t("common.try_again")}
    </Button>
  );
}

type ReadProps = {
  /** Reads that fill the same place go together: the notice then has the oldest time, every reason, and one retry for all of them. */
  query: Reads;
  /** The first read of a sheet or a dialog, which covers the notice of the page: it also speaks while the server is away. */
  modal?: boolean;
  className?: string;
};

/**
 * Whether `ReadFailure` has something to say. A section that hides while it has nothing to show stays then: "nothing"
 * may be an old answer.
 */
export function useReadFailed(query: Reads, modal = false) {
  const { state } = useConnection();
  // The restart that this tab started says so itself.
  const restarting = useExpectedRestart();
  return each(query).some(({ data, error }) => {
    if (data === undefined) return error !== null;
    return !restarting && (state === "lost" ? modal : error !== null);
  });
}

/** For reads that failed: the error where there is no data, or `NotRefreshed` above the data they keep. */
export function ReadFailure({ query, modal, className }: ReadProps) {
  const missing = new Map(each(query).flatMap(({ data, error }) => (data === undefined && error ? [[error.message, error]] : [])));
  return (
    <>
      {[...missing].map(([message, error]) => (
        <Failure key={message} error={error} className={className} />
      ))}
      <NotRefreshed query={query} modal={modal} className={className} />
    </>
  );
}

/**
 * Above data that a refresh could not renew: since when it is old, why, and another try. The data stays. Renders nothing
 * while the data is current, and nothing while the whole server is away, which `ConnectionNotice` says once for the page.
 * Put it before anything that depends on the data, such as an empty state.
 */
export function NotRefreshed({ query, modal, className }: ReadProps) {
  const lost = useConnection().state === "lost";
  const online = useOnline();
  const kept = each(query).filter(({ data }) => data !== undefined);
  const failed = useReadFailed(kept, modal);
  if (!failed) return null;
  const old = lost ? kept : kept.filter((read) => read.error);
  const errors = old.flatMap(({ error }) => error ?? []);
  // Server messages are English whatever the UI language; messages built in the browser are translated.
  const english = errors.every((error) => error instanceof HttpError && error.server);
  return (
    <div role="status" className={cn("flex flex-wrap items-center gap-x-3 gap-y-1 text-xs", className)}>
      <p className="flex min-w-0 items-start gap-1.5">
        <TriangleAlert className="text-warning-text mt-px size-3.5 shrink-0" aria-hidden />
        <span className="min-w-0 wrap-anywhere">
          <Trans
            i18nKey={!lost ? "common.not_refreshed" : online ? "common.not_refreshed_away" : "common.not_refreshed_offline"}
            values={{
              time: lastTime(Math.min(...old.map((read) => read.dataUpdatedAt))),
              // Separate details, joined as everywhere else (DESIGN.md › Copywriting).
              error: [...new Set(errors.map((error) => error.message))].join(" · "),
            }}
            components={{
              since: <span className="font-medium" />,
              reason: <span className="text-muted-foreground" lang={!lost && english ? "en" : undefined} />,
            }}
          />
        </span>
      </p>
      <TryAgain query={query} />
    </div>
  );
}

export function Empty({ title, action, children }: { title: string; action?: ReactNode; children?: ReactNode }) {
  return (
    <div className="rounded-lg border border-dashed px-6 py-16 text-center">
      <p className="font-medium">{title}</p>
      {children && <p className="text-muted-foreground mt-1">{children}</p>}
      {action && <div className="mt-4">{action}</div>}
    </div>
  );
}

/** One fact of a detail view, in a `dl` with two columns. */
export function Fact({ label, children, title }: { label: string; children: ReactNode; title?: string }) {
  return (
    <>
      <dt className="text-muted-foreground">{label}</dt>
      <dd className="min-w-0 wrap-anywhere tabular-nums" title={title}>
        {children}
      </dd>
    </>
  );
}

/** A settings category: title, description and header actions above its fields. */
export function SettingsSection({
  title,
  description,
  actions,
  className,
  children,
}: {
  title: string;
  description: ReactNode;
  actions?: ReactNode;
  className?: string;
  children: ReactNode;
}) {
  return (
    <section className={cn("max-w-3xl", className)}>
      <header className="mb-6 flex flex-wrap items-end justify-between gap-3 border-b pb-5">
        <div className="min-w-0">
          <h2 data-slot="section-title" tabIndex={-1} className="scroll-mt-16 text-lg font-medium tracking-tight lg:scroll-mt-4">
            {title}
          </h2>
          <p className="text-muted-foreground mt-1 text-pretty">{description}</p>
        </div>
        {actions && <div className="flex flex-wrap gap-2">{actions}</div>}
      </header>
      <div className="space-y-6">{children}</div>
    </section>
  );
}

/**
 * Several controls under one title, as one place for a link to go (`focusSetting`). Its title has the ID `<id>-label`.
 * The scroll margin keeps that title clear of the top bar, which is sticky below `lg`.
 */
export function SettingGroup({ id, className, ...props }: ComponentProps<"div"> & { id: string }) {
  return (
    <div
      id={id}
      role="group"
      aria-labelledby={`${id}-label`}
      className={cn("scroll-mt-16 focus-visible:rounded-lg lg:scroll-mt-4", className)}
      {...props}
    />
  );
}

/**
 * A label, its control, and an optional error and hint, both linked to the control. With `group`, it holds several
 * controls and `id` names them together.
 * `horizontal` puts the label and hint beside the control from `sm`; `row` puts a short control in a right-hand
 * column from `md`, for settings panels.
 */
export function Field({
  id,
  group,
  label,
  aside,
  value,
  hint,
  error,
  layout,
  className,
  children,
}: {
  id?: string;
  group?: boolean;
  label: ReactNode;
  /** Shown after the label but outside it, so an `InfoTip` button does not become part of the control's name. */
  aside?: ReactNode;
  /** What a slider is set to, at the end of the label row. Its thumb says the same in `aria-valuetext`. */
  value?: ReactNode;
  hint?: ReactNode;
  error?: ReactNode;
  layout?: "horizontal" | "row";
  className?: string;
  children: ReactNode;
}) {
  const auto = useId();
  const base = id ?? auto;
  const advanced = useContext(AdvancedFields)[base];
  error ??= advanced?.error;
  const describedBy = [error && `${base}-error`, hint && `${base}-hint`].filter(Boolean).join(" ") || undefined;
  const control = (
    <FieldContext value={{ "aria-describedby": describedBy, "aria-invalid": error ? true : undefined }}>{children}</FieldContext>
  );
  const errorText = error && (
    <p id={`${base}-error`} className="text-destructive text-xs">
      {error}
    </p>
  );
  const hintText = hint && (
    <p id={`${base}-hint`} className="text-muted-foreground text-xs wrap-anywhere">
      {hint}
    </p>
  );
  const labelText = <FieldLabel id={id} group={group} label={label} aside={aside} value={value} />;
  if (group && id)
    return (
      <SettingGroup id={id} aria-describedby={describedBy} className={cn("space-y-1.5", className)}>
        {labelText}
        {control}
        {errorText}
        {hintText}
      </SettingGroup>
    );
  if (layout)
    return (
      <div
        className={cn(
          "grid grid-cols-1 gap-1.5",
          layout === "row" ? "md:grid-cols-[minmax(0,1fr)_40%] md:gap-x-6" : "sm:grid-cols-[1fr_2fr] sm:gap-x-4",
          className,
        )}
      >
        <div className={cn("min-w-0 space-y-1", layout === "row" ? "md:pt-1.5" : "sm:pt-1.5")}>
          {labelText}
          {hintText}
        </div>
        <div className="min-w-0 space-y-1.5">
          {control}
          {errorText}
        </div>
      </div>
    );
  return (
    <div className={cn("space-y-1.5", className)}>
      {labelText}
      {control}
      {errorText}
      {hintText}
    </div>
  );
}

function FieldLabel({
  id,
  group,
  label,
  aside,
  value,
}: {
  id?: string;
  group?: boolean;
  label: ReactNode;
  aside?: ReactNode;
  value?: ReactNode;
}) {
  const { t } = useTranslation();
  const fields = useContext(AdvancedFields);
  const field = id ? fields[id] : undefined;
  const reset = field?.changed && field.reset;
  const text = (
    <Label
      // It names a group, the reset button and a second control of the setting.
      id={id && `${id}-label`}
      // A label belongs to one control, so on a group it points at none.
      htmlFor={group ? undefined : id}
      // On a phone the "Set by environment" badge goes below a label that leaves no room for it.
      className="min-w-0 flex-wrap gap-y-1 wrap-anywhere *:data-[slot=badge]:ml-0"
    >
      {label}
    </Label>
  );
  if (!aside && !field?.reset && value == null) return text;
  return (
    <div className="flex items-center gap-2">
      {text}
      {aside}
      {id && field?.reset && (
        <IconButton
          id={`${id}-reset`}
          label={field.resetLabel ?? t("common.reset_default")}
          aria-labelledby={`${id}-reset ${id}-label`}
          size="icon-xs"
          // It keeps its place while there is nothing to reset, and its margin keeps the row as low as the text. So
          // nothing moves when it appears.
          className={cn("-my-1.5", !reset && "invisible")}
          onClick={() => {
            field.reset?.();
            requestAnimationFrame(() => focusSetting(id));
          }}
        >
          <RotateCcw />
        </IconButton>
      )}
      {value != null && (
        <span className="ml-auto shrink-0 font-mono text-sm leading-none font-medium whitespace-nowrap tabular-nums">{value}</span>
      )}
    </div>
  );
}

/** The visible reason a setting is disabled: an environment variable sets it. */
export function Locked({ locked }: { locked: boolean }) {
  const { t } = useTranslation();
  return locked ? (
    // The only badge with a sentence in it, so its text wraps before it covers what is beside the label.
    <Badge variant="outline" className="text-muted-foreground ml-1 h-auto min-h-5 shrink whitespace-normal">
      {t("common.set_by_environment")}
    </Badge>
  ) : null;
}

/** Asks "Discard changes?" before throwing edits away. */
export function DiscardDialog({
  open,
  description,
  onKeep,
  onDiscard,
}: {
  open: boolean;
  /** Defaults to "Your unsaved changes will be lost." */
  description?: ReactNode;
  onKeep: () => void;
  onDiscard: () => void;
}) {
  const { t } = useTranslation();
  return (
    <AlertDialog open={open} onOpenChange={(next) => !next && onKeep()}>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>{t("common.discard.title")}</AlertDialogTitle>
          <AlertDialogDescription>{description ?? t("common.discard.description")}</AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>{t("common.discard.keep")}</AlertDialogCancel>
          <AlertDialogAction variant="destructive" onClick={onDiscard}>
            {t("common.discard.confirm")}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

/** Routes every way of closing an editor through one check that asks before dropping edits. */
export function useDiscardGuard(dirty: boolean, onClose: () => void) {
  const [asking, setAsking] = useState(false);
  return {
    requestClose: () => (dirty ? setAsking(true) : onClose()),
    dialog: (
      <DiscardDialog
        open={asking}
        onKeep={() => setAsking(false)}
        onDiscard={() => {
          setAsking(false);
          onClose();
        }}
      />
    ),
  };
}

/** A right-side sheet holding one form, with Cancel and the submit button in a sticky footer. */
export function EditorSheet({
  open,
  title,
  description,
  dirty,
  saving,
  error,
  notice,
  stale,
  submit,
  blocked,
  readOnly,
  onSubmit,
  onClose,
  children,
}: {
  open: boolean;
  title: string;
  description?: ReactNode;
  dirty: boolean;
  saving: boolean;
  error?: Error | null;
  /** Shown above the footer like `error`, for problems that come with their own action. */
  notice?: ReactNode;
  /** Why the entry can no longer be saved, when it changed elsewhere. The form then only closes. */
  stale?: string;
  submit: string;
  /** Nothing can be saved until something in the form ends, and the form says what. */
  blocked?: boolean;
  /** Shows the form without a submit button, for values set by the environment. */
  readOnly?: boolean;
  onSubmit: () => void;
  onClose: () => void;
  children: ReactNode;
}) {
  const { t } = useTranslation();
  const guard = useDiscardGuard(dirty, onClose);
  // `stale` already says what a conflict does, but not that a save failed for another reason.
  const shown = stale && error instanceof StaleSettings ? null : error;
  const closeOnly = readOnly || !!stale;
  // The page shows this too, but the sheet covers it.
  const settings = useSettings();
  const failed = useReadFailed(settings, true);
  // A control loses focus when a save or a change elsewhere disables it. Give it back, or move on to Close.
  const focused = useRef<HTMLElement | null>(null);
  const close = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (!open) focused.current = null;
    const lost = () => document.activeElement === document.body || !!document.activeElement?.matches(":disabled");
    if (saving || !focused.current || !lost()) return;
    focused.current.focus();
    if (lost()) close.current?.focus();
  }, [open, saving, closeOnly]);
  return (
    <>
      <Sheet open={open} onOpenChange={(next) => !next && guard.requestClose()}>
        <SheetContent className="gap-0 data-[side=right]:w-full data-[side=right]:sm:max-w-xl">
          <form
            className="flex min-h-0 flex-1 flex-col"
            onFocusCapture={(e) => {
              focused.current = e.target;
            }}
            onSubmit={(e) => {
              e.preventDefault();
              onSubmit();
            }}
          >
            <SheetHeader className="border-b pr-12">
              <SheetTitle>{title}</SheetTitle>
              {description && <SheetDescription>{description}</SheetDescription>}
            </SheetHeader>
            <div className="flex-1 space-y-6 overflow-y-auto p-4">{children}</div>
            {failed && (
              <div className="border-t p-4">
                <ReadFailure query={settings} modal />
              </div>
            )}
            {shown || stale ? (
              <div className="space-y-3 border-t p-4">
                {shown && <Failure error={shown} />}
                {stale && (
                  <p role="alert" className="text-destructive text-sm">
                    {stale}
                  </p>
                )}
              </div>
            ) : (
              notice && <div className="border-t p-4">{notice}</div>
            )}
            <SheetFooter className="flex-row justify-end border-t">
              <Button ref={close} type="button" variant="outline" onClick={guard.requestClose}>
                {closeOnly ? t("common.close") : t("common.cancel")}
              </Button>
              {!closeOnly && (
                <Button disabled={saving || blocked}>
                  {saving && <Loader2 className="animate-spin" />}
                  {submit}
                </Button>
              )}
            </SheetFooter>
          </form>
        </SheetContent>
      </Sheet>
      {guard.dialog}
    </>
  );
}

/** Related fields under a meta-label heading. */
export function FieldGroup({ title, children }: { title: string; children: ReactNode }) {
  const id = useId();
  return (
    <section aria-labelledby={id} className="space-y-4">
      <h3 id={id} className={metaLabel}>
        {title}
      </h3>
      {children}
    </section>
  );
}

const metaLabel = "text-muted-foreground text-xs font-medium tracking-wide uppercase";

/** A settings group: one bordered panel whose rows are split by dividers, under an optional meta-label heading. */
export function SettingsPanel({ title, children }: { title?: string; children: ReactNode }) {
  const id = useId();
  return (
    <section aria-labelledby={title && id} className="space-y-2">
      {title && (
        <h3 id={id} className={metaLabel}>
          {title}
        </h3>
      )}
      <div className="bg-card divide-y rounded-lg border *:p-4">{children}</div>
    </section>
  );
}

/** Keyed by control ID. A locked override counts, but has no reset. `resetLabel`: when it goes back to something else than the default. */
type AdvancedFieldMap = Record<string, { changed: boolean; reset?: () => void; resetLabel?: string; error?: ReactNode }>;
const AdvancedFields = createContext<AdvancedFieldMap>({});

/**
 * Moves the focus to a setting and brings it into view. Returns false when nothing there can take the focus, as in a
 * closed group. A locked or disabled control cannot: then its label does, which says that the environment sets it.
 */
export function focusSetting(id: string): boolean {
  const setting = document.getElementById(id);
  const group = setting?.role === "group";
  const places = [
    group ? setting : (setting?.querySelector<HTMLElement>('[role="slider"]') ?? setting),
    document.querySelector<HTMLElement>(`label[for="${CSS.escape(id)}"]`),
  ];
  return places.some((place) => {
    if (!place) return false;
    // A group or a label takes the focus only for a link. The hint of a control that is off often says why, and its
    // label has none.
    const label = place instanceof HTMLLabelElement;
    const borrowed = place === setting ? group : label;
    const hint = label && places[0]?.getAttribute("aria-describedby");
    if (borrowed) place.tabIndex = -1;
    if (hint) place.setAttribute("aria-describedby", hint);
    const giveBack = () => {
      if (borrowed) place.removeAttribute("tabindex");
      if (hint) place.removeAttribute("aria-describedby");
    };
    // The ring shows after a click or a tap too, because the user has to find where the link went.
    place.focus({ preventScroll: true, focusVisible: true });
    if (document.activeElement !== place) {
      giveBack();
      return false;
    }
    place.scrollIntoView({ block: group ? "start" : "center" });
    if (!borrowed) return true;
    // A click on the page ends that, because a group would take the focus from every click inside it. A click in a
    // dialog does not: the focus comes back here when the dialog closes.
    const end = () => {
      if (place.closest('[aria-hidden="true"]')) return;
      giveBack();
      removeEventListener("mousedown", end, true);
    };
    addEventListener("mousedown", end, true);
    return true;
  });
}

export function AdvancedSettings({
  fields,
  summary,
  children,
}: {
  fields: AdvancedFieldMap;
  /** Names what the closed group holds, so people find a setting without opening every group. */
  summary: string;
  children: ReactNode;
}) {
  const { t } = useTranslation();
  const summaryId = useId();
  const { hash, key } = useLocation();
  const target = Object.hasOwn(fields, hash.slice(1)) ? hash.slice(1) : undefined;
  const ids = Object.keys(fields);
  const changed = ids.filter((id) => fields[id]?.changed);
  const error = ids.find((id) => fields[id]?.error);
  const [open, setOpen] = useState(!!(changed.length || error || target));
  const content = useRef<HTMLDivElement>(null);
  // A refresh can bring in an override from another browser. Respect a manual collapse until then, also when one of the
  // overrides goes away.
  const overrides = changed.join(" ");
  const known = useRef<string[]>([]);
  useEffect(() => {
    const now = overrides.split(" ").filter(Boolean);
    if (now.some((id) => !known.current.includes(id))) setOpen(true);
    known.current = now;
  }, [overrides]);
  // A link only opens the group: `useSettingLink` moves the focus. `key` changes when the same link is used again.
  useEffect(() => {
    if (target) setOpen(true);
  }, [target, key]);
  // Focus waits for the render that opens the group: a field in a closed one cannot take it. A new object each time,
  // so an error that comes back moves it again.
  const [revealed, setRevealed] = useState<{ id: string }>();
  useEffect(() => {
    if (!error) return;
    setOpen(true);
    setRevealed({ id: error });
  }, [error]);
  const trigger = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (revealed && !focusSetting(revealed.id)) trigger.current?.focus();
  }, [revealed]);
  return (
    <Collapsible
      className="group/advanced space-y-4"
      open={open}
      onOpenChange={(next) => {
        // A blank number must never leave the form and become null in the PATCH.
        const invalid = content.current?.querySelector<HTMLInputElement>("input:invalid");
        if (!next && invalid) return void invalid.reportValidity();
        setOpen(next);
      }}
    >
      <div className="space-y-1">
        <h3>
          <CollapsibleTrigger
            ref={trigger}
            aria-describedby={open ? undefined : summaryId}
            className="text-muted-foreground hover:text-foreground relative flex min-h-5 flex-wrap items-center gap-1.5 rounded-sm text-xs font-medium tracking-wide uppercase after:absolute after:-inset-x-2 after:-inset-y-3"
          >
            <ChevronRight className="size-3.5 transition-transform group-data-[state=open]/advanced:rotate-90" />
            <Glasses className="text-primary size-4" />
            {t("common.advanced_settings")}
            {changed.length > 0 && (
              <Badge variant="secondary" className="tracking-normal normal-case">
                {t("common.advanced_changed", { count: changed.length })}
              </Badge>
            )}
          </CollapsibleTrigger>
        </h3>
        {!open && (
          <p id={summaryId} className="text-muted-foreground pl-10.5 text-xs">
            {summary}
          </p>
        )}
      </div>
      <CollapsibleContent ref={content} forceMount className="space-y-4 data-[state=closed]:hidden">
        <AdvancedFields value={fields}>{children}</AdvancedFields>
      </CollapsibleContent>
    </Collapsible>
  );
}

export function HowItWorks({ label, children }: { label: string; children: ReactNode }) {
  const { t } = useTranslation();
  return (
    <Collapsible className="group/how mt-2">
      <CollapsibleTrigger
        aria-label={label}
        className="text-muted-foreground hover:text-foreground relative flex items-center gap-1 rounded-sm text-xs font-medium after:absolute after:-inset-x-2 after:-inset-y-1.5"
      >
        <ChevronRight className="size-3.5 transition-transform group-data-[state=open]/how:rotate-90" />
        {t("maintenance.job.how_it_works")}
      </CollapsibleTrigger>
      <CollapsibleContent>
        <ul className="text-muted-foreground mt-2 max-w-prose list-disc space-y-1 pl-4 text-xs">
          {children}
        </ul>
      </CollapsibleContent>
    </Collapsible>
  );
}

/** A switch row: label and hint on the left, the switch on the right. */
export function Toggle({
  id,
  label,
  aside,
  hint,
  checked,
  disabled,
  waits,
  onChange,
}: {
  id: string;
  label: ReactNode;
  /** As in `Field`: after the label, outside the switch's name. */
  aside?: ReactNode;
  hint?: ReactNode;
  checked: boolean;
  disabled?: boolean;
  /** Off limits for now. Unlike a `disabled` switch it keeps focus, so its hint can say why. */
  waits?: boolean;
  onChange: (checked: boolean) => void;
}) {
  const error = useContext(AdvancedFields)[id]?.error;
  return (
    <div className="flex items-start justify-between gap-4">
      <div className="min-w-0">
        <FieldLabel id={id} label={label} aside={aside} />
        {error && <p id={`${id}-error`} className="text-destructive mt-1 text-xs">{error}</p>}
        {hint && (
          <p id={`${id}-hint`} className="text-muted-foreground mt-1 text-xs wrap-anywhere">
            {hint}
          </p>
        )}
      </div>
      <Switch
        id={id}
        className="mt-px aria-disabled:cursor-not-allowed aria-disabled:opacity-50"
        aria-disabled={waits || undefined}
        aria-invalid={error ? true : undefined}
        aria-describedby={[error && `${id}-error`, hint && `${id}-hint`].filter(Boolean).join(" ") || undefined}
        checked={checked}
        disabled={disabled}
        onCheckedChange={(next) => !waits && onChange(next)}
      />
    </div>
  );
}

/** An info icon that explains something on hover, focus or tap. */
export function InfoTip({ label, children }: { label: string; children: ReactNode }) {
  const [open, setOpen] = useState(false);
  return (
    <Tooltip open={open} onOpenChange={setOpen}>
      <TooltipTrigger
        asChild
        onClick={(e) => {
          // Touch never hovers; without this the tooltip's own click handler closes it.
          e.preventDefault();
          setOpen(true);
        }}
      >
        <button
          type="button"
          aria-label={label}
          className="text-muted-foreground hover:text-foreground relative inline-flex rounded-sm align-middle after:absolute after:-inset-2"
        >
          <Info className="size-3.5" />
        </button>
      </TooltipTrigger>
      <TooltipContent className="max-w-xs text-pretty">{children}</TooltipContent>
    </Tooltip>
  );
}

/** A selectable card: an option card, or an action card that starts a change. */
export const choiceCard = "bg-card flex min-w-0 flex-col justify-start rounded-lg border p-3 text-left transition-colors disabled:opacity-50";

/** One radio group of cards: one Tab stop, arrow keys move and select. */
export function OptionCards<T extends string>({
  label,
  value,
  options,
  disabled,
  className,
  onChange,
}: {
  label: string;
  value: T;
  options: { value: T; title: ReactNode; description: ReactNode; meta?: ReactNode }[];
  disabled?: boolean;
  className?: string;
  onChange: (value: T) => void;
}) {
  return (
    <RadioGroup.Root
      aria-label={label}
      value={value}
      disabled={disabled}
      onValueChange={(v) => onChange(v as T)}
      className={cn("grid gap-2 @xl:grid-cols-3", className)}
    >
      {options.map((o) => (
        <RadioGroup.Item
          key={o.value}
          value={o.value}
          className={cn(
            choiceCard,
            "hover:bg-accent/60 data-[state=checked]:border-primary data-[state=checked]:ring-primary data-[state=checked]:hover:bg-card data-[state=checked]:ring-1",
          )}
        >
          <span className="flex flex-wrap items-center gap-1.5 font-medium wrap-anywhere">{o.title}</span>
          <span className="text-muted-foreground mt-1 block text-xs">{o.description}</span>
          {o.meta && <span className="text-muted-foreground mt-2 block font-mono text-xs tabular-nums">{o.meta}</span>}
        </RadioGroup.Item>
      ))}
    </RadioGroup.Root>
  );
}

/** Bordered container for a table, so tables read as one panel. */
export function Panel({ children, className, ref }: { children: ReactNode; className?: string; ref?: Ref<HTMLDivElement> }) {
  return (
    <div ref={ref} className={cn("bg-card overflow-hidden rounded-lg border", className)}>
      {children}
    </div>
  );
}

export type Tone = "success" | "warning" | "destructive" | "primary" | "muted";

const dots: Record<Tone, string> = {
  success: "bg-success",
  warning: "bg-warning",
  destructive: "bg-destructive",
  primary: "bg-primary",
  muted: "bg-muted-foreground/50",
};

/**
 * A coloured dot followed by a label; `compact` sets the label in `text-xs` below `sm`.
 * `dot` shows only the dot below `sm` and keeps the label for screen readers, for columns too narrow for text.
 * `wrap` lets a long label wrap under itself, with the dot on its first line.
 */
export function Status({
  tone,
  className,
  children,
  compact,
  dot,
  wrap,
}: {
  tone: Tone;
  className?: string;
  children: ReactNode;
  compact?: boolean;
  dot?: boolean;
  wrap?: boolean;
}) {
  return (
    <span
      className={cn(
        "inline-flex",
        wrap ? "items-start whitespace-normal" : "items-center whitespace-nowrap",
        compact ? "gap-1.5 text-xs sm:gap-2 sm:text-sm" : "gap-2",
        className,
      )}
    >
      <span data-slot="status-dot" className={cn("size-2 shrink-0 rounded-full", wrap && (compact ? "mt-1 sm:mt-1.5" : "mt-1.5"), dots[tone])} aria-hidden />
      {dot ? <span className="sr-only sm:not-sr-only">{children}</span> : wrap ? <span className="min-w-0">{children}</span> : children}
    </span>
  );
}

/** The color of a series, beside its name in a legend. */
export function Swatch({ color, className }: { color?: string; className?: string }) {
  return <span data-slot="swatch" aria-hidden className={cn("size-2 shrink-0 rounded-full", className)} style={{ background: color }} />;
}

/** Episode tags win over years, so a year in an episode title stays muted; greedy, so the last tag wins. */
const RELEASE_TAGS = [
  /^(.*[. _]S\d{1,3}(?:E\d{1,4})*)([. _].*)$/i,
  /^(.*[. _](?:(?:19|20)\d\d(?:[. _-]\d\d[. _-]\d\d)?|2100))([. _].*)$/,
];

/** A release name with everything after its episode tag or year muted, so the title stands out. */
export function ReleaseName({ name }: { name: string }) {
  const match = RELEASE_TAGS.map((tag) => tag.exec(name)).find(Boolean);
  if (!match) return name;
  return (
    <>
      {match[1]}
      <span className="text-muted-foreground">{match[2]}</span>
    </>
  );
}

/** Rows per page; lists fetch one extra row to know whether a next page exists. */
export const PAGE = 50;

// The tables below hold message IDs. The component that shows one calls `t()` on it.

export const healthStates: Record<Schemas["ItemHealth"], MessageKey> = {
  unchecked: "health.state.unchecked",
  healthy: "health.state.healthy",
  degraded: "health.state.degraded",
  suspect: "health.state.suspect",
  repairing: "health.state.repairing",
  hidden: "health.state.hidden",
  action_needed: "health.state.action_needed",
  ignored: "health.state.ignored",
};

export const healthTones: Record<Schemas["ItemHealth"], Tone> = {
  unchecked: "muted",
  healthy: "success",
  degraded: "warning",
  suspect: "warning",
  repairing: "primary",
  hidden: "primary",
  action_needed: "destructive",
  ignored: "muted",
};

export const checkResults: Record<Schemas["CheckResult"], MessageKey> = {
  healthy: "health.check.healthy",
  degraded: "health.check.degraded",
  missing: "health.check.missing",
  damaged: "health.check.damaged",
  inconclusive: "health.check.inconclusive",
};

const checkTones: Record<Schemas["CheckResult"], Tone> = {
  healthy: "success",
  degraded: "warning",
  missing: "destructive",
  damaged: "destructive",
  inconclusive: "muted",
};

export const checkRepairs: Record<Schemas["CheckRepair"], MessageKey | null> = {
  none: null,
  replacement_requested: "health.repair.replacement_requested",
  replaced: "health.repair.replaced",
  action_needed: "health.repair.action_needed",
  deleted: "health.repair.deleted",
};

/** One health-check row: its result and, when one happened, the repair step. */
export function CheckStatus({ check }: { check: { result: Schemas["CheckResult"]; repair: Schemas["CheckRepair"] } }) {
  const { t } = useTranslation();
  const repair = checkRepairs[check.repair];
  return (
    <Status tone={checkTones[check.result]} wrap>
      {t(checkResults[check.result])}
      {repair && <span className="text-muted-foreground"> · {t(repair)}</span>}
    </Status>
  );
}

/** `offset` while it is inside a list of `total` rows; otherwise the list's last page, so a list that shrank stays in view. */
export function pageWithin(offset: number, total: number) {
  return offset < total ? offset : Math.max(0, Math.ceil(total / PAGE) - 1) * PAGE;
}

export function Pager({ offset, more, onChange }: { offset: number; more: boolean; onChange: (offset: number) => void }) {
  const { t } = useTranslation();
  if (offset === 0 && !more) return null;
  return (
    <div className="mt-4 flex items-center justify-end gap-2">
      <span className="text-muted-foreground mr-2 tabular-nums">{t("common.pager.page", { page: offset / PAGE + 1 })}</span>
      <Button variant="outline" size="sm" disabled={offset === 0} onClick={() => onChange(Math.max(0, offset - PAGE))}>
        <ChevronLeft />
        {t("common.pager.previous")}
      </Button>
      <Button variant="outline" size="sm" disabled={!more} onClick={() => onChange(offset + PAGE)}>
        {t("common.pager.next")}
        <ChevronRight />
      </Button>
    </div>
  );
}

/**
 * The toolbar of a table whose rows can be selected: on the left how many are selected, with links to select every
 * match once a whole page is selected and to clear the selection (`idle` when nothing is); on the right the bulk
 * actions in `children`.
 */
export function SelectionBar({
  selected,
  total,
  pageSelected,
  onSelectAll,
  onClear,
  selectingAll,
  idle,
  children,
}: {
  selected: number;
  total: number;
  pageSelected: boolean;
  onSelectAll: () => void;
  onClear: () => void;
  selectingAll?: boolean;
  idle: ReactNode;
  children: ReactNode;
}) {
  const { t } = useTranslation();
  const link = "px-0";
  return (
    <div className="mb-3 flex flex-wrap items-center gap-2">
      <div className="text-muted-foreground mr-auto flex flex-wrap items-center gap-x-3 gap-y-1 tabular-nums" aria-live="polite">
        {selected === 0 ? (
          idle
        ) : (
          <>
            {/* Rows come and go while ids stay selected, so equal counts do not prove that every row is selected:
                the bar never says "all", and Select all stays offered to take the current list again. */}
            <span>{t("common.selection.selected", { count: selected })}</span>
            {pageSelected && (
              <Button variant="link" size="sm" className={link} disabled={selectingAll} onClick={onSelectAll}>
                {selectingAll && <Loader2 className="animate-spin" />}
                {t("common.selection.select_all", { count: total })}
              </Button>
            )}
            <Button variant="link" size="sm" className={link} onClick={onClear}>
              {t("common.selection.clear")}
            </Button>
          </>
        )}
      </div>
      <div className="flex flex-wrap items-center gap-2">{children}</div>
    </div>
  );
}

/** The header checkbox of a selectable table: selects the rows `ids` on this page, or clears them when all are. */
export function PageCheckbox({
  ids,
  selected,
  onChange,
  label,
  disabled,
}: {
  ids: string[];
  selected: ReadonlySet<string>;
  onChange: (next: Set<string>) => void;
  label?: string;
  /** While the rows shown belong to another page than the one asked for. */
  disabled?: boolean;
}) {
  const { t } = useTranslation();
  const on = ids.filter((id) => selected.has(id)).length;
  const all = ids.length > 0 && on === ids.length;
  return (
    <Checkbox
      aria-label={label ?? t("common.selection.select_page")}
      disabled={disabled}
      checked={all ? true : on > 0 ? "indeterminate" : false}
      onCheckedChange={() => {
        const next = new Set(selected);
        for (const id of ids) {
          if (all) next.delete(id);
          else next.add(id);
        }
        onChange(next);
      }}
    />
  );
}

/** An icon-only button whose `label` is both its accessible name and its tooltip. */
export function IconButton({
  label,
  variant = "ghost",
  size = "icon-sm",
  ...props
}: { label: string } & Omit<ComponentProps<typeof Button>, "aria-label" | "title">) {
  return (
    <Tooltip>
      <TooltipTrigger asChild>
        <Button type="button" variant={variant} size={size} aria-label={label} {...props} />
      </TooltipTrigger>
      <TooltipContent>{label}</TooltipContent>
    </Tooltip>
  );
}

/** A button that asks before running `onConfirm`; with `icon`, it is an `IconButton` named `label`. */
export function ConfirmButton({
  label,
  icon,
  title,
  message,
  confirm,
  onConfirm,
  variant = "ghost",
  confirmVariant,
  size = "sm",
  disabled,
}: ({ label: ReactNode; icon?: undefined } | { label: string; icon: ReactNode }) & {
  title: string;
  message: ReactNode;
  confirm: string;
  onConfirm: () => void;
  variant?: "ghost" | "outline" | "destructive";
  /** The dialog's confirm button: `default` for a confirmation that deletes nothing, such as a backup. */
  confirmVariant?: "default" | "destructive";
  size?: "sm" | "icon-sm" | "icon";
  disabled?: boolean;
}) {
  const [open, setOpen] = useState(false);
  return (
    <>
      {icon ? (
        <IconButton label={label as string} variant={variant} size={size === "sm" ? "icon-sm" : size} disabled={disabled} onClick={() => setOpen(true)}>
          {icon}
        </IconButton>
      ) : (
        <Button type="button" variant={variant} size={size} disabled={disabled} onClick={() => setOpen(true)}>
          {label}
        </Button>
      )}
      <ConfirmDialog
        open={open}
        onOpenChange={setOpen}
        variant={confirmVariant}
        title={title}
        message={message}
        confirm={confirm}
        onConfirm={onConfirm}
      />
    </>
  );
}

/** The dialog behind `ConfirmButton`, for confirmations opened from somewhere else, such as a menu. */
export function ConfirmDialog({
  open,
  onOpenChange,
  title,
  message,
  confirm,
  onConfirm,
  variant = "destructive",
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  message: ReactNode;
  confirm: string;
  onConfirm: () => void;
  /** `default` for a confirmation that deletes nothing. */
  variant?: "default" | "destructive";
}) {
  const { t } = useTranslation();
  return (
    <AlertDialog open={open} onOpenChange={onOpenChange}>
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>{title}</AlertDialogTitle>
          <AlertDialogDescription className="break-words">{message}</AlertDialogDescription>
        </AlertDialogHeader>
        <AlertDialogFooter>
          <AlertDialogCancel>{t("common.cancel")}</AlertDialogCancel>
          <AlertDialogAction variant={variant} onClick={onConfirm}>
            {confirm}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

/** Confirms an irreversible bulk delete: the button stays disabled until `expected` is typed exactly. */
export function TextConfirmDialog({
  open,
  onOpenChange,
  title,
  message,
  expected,
  confirm,
  onConfirm,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  title: string;
  message: ReactNode;
  expected: string;
  confirm: string;
  onConfirm: () => void;
}) {
  const { t } = useTranslation();
  const [typed, setTyped] = useState("");
  const id = useId();
  return (
    <AlertDialog
      open={open}
      onOpenChange={(next) => {
        if (!next) setTyped("");
        onOpenChange(next);
      }}
    >
      <AlertDialogContent>
        <AlertDialogHeader>
          <AlertDialogTitle>{title}</AlertDialogTitle>
          <AlertDialogDescription className="break-words">{message}</AlertDialogDescription>
        </AlertDialogHeader>
        <div className="space-y-1.5">
          <Label htmlFor={id}>
            <Trans i18nKey="common.type_to_confirm" values={{ expected }} components={{ code: <span className="font-mono" /> }} />
          </Label>
          <Input id={id} value={typed} autoComplete="off" onChange={(e) => setTyped(e.target.value)} />
        </div>
        <AlertDialogFooter>
          <AlertDialogCancel>{t("common.cancel")}</AlertDialogCancel>
          <AlertDialogAction variant="destructive" disabled={typed.trim() !== expected} onClick={onConfirm}>
            {confirm}
          </AlertDialogAction>
        </AlertDialogFooter>
      </AlertDialogContent>
    </AlertDialog>
  );
}

/**
 * One table-row action; `href` downloads, `confirm` asks first and marks the action destructive. `destructive` marks
 * an action that opens its own confirmation dialog.
 */
export type RowAction = {
  label: string;
  icon: ReactNode;
  onSelect?: () => void;
  href?: string;
  disabled?: boolean;
  confirm?: { title: string; message: ReactNode; confirm: string };
  destructive?: boolean;
};

/**
 * Row actions, most common first: up to two show as icon buttons; beyond that the first shows and the rest move
 * into an overflow menu, destructive ones last after a separator.
 */
export function RowActions({ name, actions }: { name: string; actions: (RowAction | false | null | undefined)[] }) {
  const { t } = useTranslation();
  const [confirming, setConfirming] = useState<RowAction>();
  const list = actions.filter((a): a is RowAction => !!a);
  const inline = list.length <= 2 ? list : list.slice(0, 1);
  const rest = list.slice(inline.length);
  const isDestructive = (a: RowAction) => !!a.confirm || !!a.destructive;
  const safe = rest.filter((a) => !isDestructive(a));
  const destructive = rest.filter(isDestructive);
  const run = (a: RowAction) => (a.confirm ? setConfirming(a) : a.onSelect?.());
  const item = (a: RowAction) =>
    a.href ? (
      <DropdownMenuItem key={a.label} asChild disabled={a.disabled}>
        <a href={a.href} download>
          {a.icon}
          {a.label}
        </a>
      </DropdownMenuItem>
    ) : (
      <DropdownMenuItem key={a.label} variant={isDestructive(a) ? "destructive" : "default"} disabled={a.disabled} onSelect={() => run(a)}>
        {a.icon}
        {a.label}
      </DropdownMenuItem>
    );
  return (
    <div className="flex justify-end gap-2">
      {inline.map((a) =>
        a.href ? (
          <IconButton key={a.label} label={a.label} disabled={a.disabled} asChild>
            <a href={a.href} download>
              {a.icon}
            </a>
          </IconButton>
        ) : (
          <IconButton key={a.label} label={a.label} disabled={a.disabled} onClick={() => run(a)}>
            {a.icon}
          </IconButton>
        ),
      )}
      {rest.length > 0 && (
        <DropdownMenu>
          <DropdownMenuTrigger asChild>
            <IconButton label={t("common.more_actions", { name })}>
              <Ellipsis />
            </IconButton>
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end">
            {safe.map(item)}
            {safe.length > 0 && destructive.length > 0 && <DropdownMenuSeparator />}
            {destructive.map(item)}
          </DropdownMenuContent>
        </DropdownMenu>
      )}
      {confirming?.confirm && (
        <ConfirmDialog
          open
          onOpenChange={(open) => !open && setConfirming(undefined)}
          {...confirming.confirm}
          onConfirm={() => confirming.onSelect?.()}
        />
      )}
    </div>
  );
}

/** A required number setting. A cleared field is `NaN`, not 0: it stays empty and unsaved, and `required` stops the save. */
export function NumberInput({
  value,
  onChange,
  ...props
}: Omit<ComponentProps<typeof Input>, "type" | "required" | "value" | "onChange"> & {
  value: number;
  onChange: (value: number) => void;
}) {
  return (
    <Input
      type="number"
      required
      value={Number.isNaN(value) ? "" : value}
      onChange={(e) => onChange(e.target.valueAsNumber)}
      {...props}
    />
  );
}

/**
 * Points at the first empty or out-of-range number of a form. A button that sends a draft without submitting the form
 * asks this first, because an empty number would reach the server as null.
 */
export function hasInvalidNumber(form: HTMLFormElement | null) {
  const input = form?.querySelector<HTMLInputElement>('input[type="number"]:invalid');
  input?.reportValidity();
  return !!input;
}

/**
 * A list of literal strings, one input per entry; nothing is split or rewritten.
 * The caller gives every label as a whole message, because a label built from parts cannot be translated.
 */
export function TextList({
  value,
  locked,
  onChange,
  item,
  remove,
  add,
  placeholder,
  empty,
}: {
  value: string[];
  locked: boolean;
  onChange: (value: string[]) => void;
  /** The accessible name of entry `n`, counted from 1: "Trusted proxy 2". */
  item: (n: number) => string;
  /** The label of the button that removes entry `n`: "Remove trusted proxy 2". */
  remove: (n: number) => string;
  /** The label of the button that adds an entry: "Add proxy". */
  add: string;
  placeholder: string;
  empty: string;
}) {
  return (
    <div className="space-y-2">
      {value.map((entry, i) => (
        <div key={i} className="flex gap-2">
          <Input
            aria-label={item(i + 1)}
            className="font-mono"
            placeholder={placeholder}
            spellCheck={false}
            autoCapitalize="off"
            disabled={locked}
            value={entry}
            onChange={(e) => onChange(value.map((p, j) => (j === i ? e.target.value : p)))}
          />
          {!locked && (
            <IconButton size="icon" label={remove(i + 1)} onClick={() => onChange(value.filter((_, j) => j !== i))}>
              <Trash2 />
            </IconButton>
          )}
        </div>
      ))}
      {value.length === 0 && <p className="text-muted-foreground">{empty}</p>}
      {!locked && (
        <Button type="button" variant="outline" size="sm" onClick={() => onChange([...value, ""])}>
          <Plus />
          {add}
        </Button>
      )}
    </div>
  );
}
