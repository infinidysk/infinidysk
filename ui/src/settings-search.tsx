import { useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { Search } from "lucide-react";
import { useTranslation } from "react-i18next";
import { useLocation, useNavigate } from "react-router";
import type { Schemas } from "./api/client";
import type { MessageKey } from "./i18n";
import { useMaintenance } from "./maintenance";
import { categories, entries, type Entry, reason, search, type Shown, type Slug } from "./settings-index";
import { TO_TITLE } from "./settings";
import { dropRepeats } from "./settings-link";
import { Button } from "@/components/ui/button";
import { Command, CommandInput, CommandItem, CommandList } from "@/components/ui/command";
import { Dialog, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { cn } from "@/lib/utils";

/** On a Mac, Ctrl+K deletes text in a field, so only ⌘K opens the search there. */
const mac = /mac|iphone|ipad/i.test(navigator.platform);

const onViewport = (change: () => void) => {
  visualViewport?.addEventListener("resize", change);
  return () => visualViewport?.removeEventListener("resize", change);
};
/**
 * The height that the keyboard of a phone or tablet leaves, which the `dvh` unit does not count. A zoom with two fingers
 * also makes the visual viewport smaller, but it only magnifies the dialog, so it does not count here.
 */
const useHeight = () =>
  useSyncExternalStore(onViewport, () => (visualViewport ? Math.round(visualViewport.height * visualViewport.scale) : innerHeight));

/** The button on every settings page that finds a setting and goes to it. The dialog changes no setting and starts no job. */
export function SettingsSearch({ view, current }: { view: Schemas["SettingsView"]; current: Slug }) {
  const { t, i18n } = useTranslation();
  const navigate = useNavigate();
  const location = useLocation();
  const height = useHeight();
  const [open, setOpen] = useState(false);
  const [typed, setTyped] = useState("");
  const button = useRef<HTMLButtonElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const chosen = useRef<Entry | null>(null);

  // Only then the settings do not tell which jobs the server has.
  const maintenance = useMaintenance(view.restart_required).data;
  const all = useMemo(() => {
    // Messages as the catalog has them: a placeholder has no value here, and `count` picks a plural form.
    const raw = { skipInterpolation: true, count: 2 } as const;
    const english = i18n.getFixedT("en");
    const jobs = view.restart_required ? maintenance?.jobs.map((j) => j.job) : undefined;
    return entries(view, [(key: MessageKey) => t(key, raw), (key: MessageKey) => english(key, raw)], jobs);
  }, [view, maintenance, t, i18n]);
  const found = useMemo(() => search(all, typed), [all, typed]);
  // The first result is the active one after each change, so it has to be in sight.
  useLayoutEffect(() => {
    list.current?.scrollTo(0, 0);
  }, [typed]);

  const show = () => {
    // A provider that the keyboard is moving hears every key, and Enter would drop it.
    if (document.querySelector('[aria-roledescription][aria-pressed="true"]')) return;
    dropRepeats();
    chosen.current = null;
    setTyped("");
    setOpen(true);
  };
  // Back and Forward go to another place, and the link there owns the focus.
  useEffect(() => {
    chosen.current = null;
    setOpen(false);
  }, [location]);
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      const { metaKey, ctrlKey, altKey, shiftKey, key } = event;
      // A browser that fills in a password sends an event without a key.
      if (key?.toLowerCase() !== "k" || altKey || shiftKey || (mac ? !metaKey || ctrlKey : !ctrlKey || metaKey)) return;
      // A dialog, sheet or list that is open covers this button and keeps the keyboard.
      if (!open && button.current?.closest('[aria-hidden="true"]')) return;
      event.preventDefault();
      if (!open) show();
    };
    addEventListener("keydown", onKey);
    return () => removeEventListener("keydown", onKey);
  }, [open]);

  const item = (entry: Entry) => {
    const why = reason(entry, typed);
    return (
      <CommandItem
        key={entry.key}
        value={entry.key}
        onSelect={() => {
          chosen.current = entry;
          setOpen(false);
        }}
      >
        {/* A category leads to its page, not to a setting on it. */}
        <Text shown={entry.label} className={cn("block", !entry.id && "font-medium")} />
        <Place parts={entry.place} />
        {why && <Place parts={why.within ? [why.within, why] : [why]} />}
      </CommandItem>
    );
  };

  return (
    <>
      <Button
        ref={button}
        type="button"
        variant="outline"
        className="text-muted-foreground w-full justify-start"
        aria-keyshortcuts={mac ? "Meta+K" : "Control+K"}
        onClick={(event) => {
          // Safari does not focus a button on a click, and Escape goes back to what had the focus.
          event.currentTarget.focus();
          show();
        }}
      >
        <Search />
        <span className="truncate">{t("settings.search.button")}</span>
        {/* A phone has no such keys, and a screen reader has them from `aria-keyshortcuts`. */}
        <kbd aria-hidden className="ml-auto hidden shrink-0 font-sans text-xs md:inline">{mac ? "⌘K" : t("settings.search.shortcut_ctrl")}</kbd>
      </Button>
      <Dialog open={open} onOpenChange={setOpen}>
        <DialogContent
          // Near the top, and it ends 1rem above what is in sight, so the keyboard of a phone or tablet does not cover the list.
          className="top-(--top) flex translate-y-0 flex-col gap-0 overflow-hidden p-0 [--top:1rem] sm:max-w-lg sm:[@media(min-height:40rem)]:[--top:12dvh]"
          style={{ maxHeight: `calc(${height}px - var(--top) - 1rem)` }}
          onCloseAutoFocus={(event) => {
            dropRepeats();
            const entry = chosen.current;
            chosen.current = null;
            // Without the button the page is gone: Back was quicker.
            if (!entry || !button.current) return;
            // Only now is the page in reach again. The question about unsaved edits returns the focus to this button.
            event.preventDefault();
            button.current.focus({ preventScroll: true });
            // Without a path it stays on this page, whatever its address looks like, and unsaved edits stay too.
            const pathname = entry.category === current ? undefined : `/settings/${entry.category}`;
            void navigate({ pathname, hash: entry.id && `#${entry.id}` }, { state: entry.id ? null : TO_TITLE });
          }}
        >
          <DialogTitle className="sr-only">{t("settings.search.button")}</DialogTitle>
          <DialogDescription className="sr-only">{t("settings.search.description")}</DialogDescription>
          {/* It gets the results sorted: its own filter leaves them in the wrong order once the text is cleared. */}
          <Command label={t("settings.search.button")} shouldFilter={false} vimBindings={false}>
            <CommandInput value={typed} onValueChange={setTyped} placeholder={t("settings.search.button")} />
            <CommandList ref={list} label={t("settings.search.results_label")} className="max-h-96">
              {typed.trim() ? (
                <div className={cn(found.length > 0 && "p-1")}>{found.map(item)}</div>
              ) : (
                // The whole list, one block for each category.
                categories.map(({ slug }) => (
                  <div key={slug} role="presentation" className="p-1 not-first:border-t">
                    {found.filter((entry) => entry.category === slug).map(item)}
                  </div>
                ))
              )}
            </CommandList>
          </Command>
          <p
            role="status"
            // A click here keeps the focus in the search field.
            onMouseDown={(event) => event.preventDefault()}
            className={cn("text-muted-foreground shrink-0 px-3 py-2 text-xs tabular-nums", found.length > 0 && "border-t")}
          >
            {found.length > 0 ? (
              t("settings.search.results", { count: found.length })
            ) : (
              <>
                {t("settings.search.none")}
                {/* What people look for here, and no settings page has. */}
                <span className="mt-1 block">{t("settings.search.elsewhere")}</span>
              </>
            )}
          </p>
        </DialogContent>
      </Dialog>
    </>
  );
}

/** Where a result is, or the text that matched: one muted line, from the outside in. */
const Place = ({ parts }: { parts: Shown[] }) => (
  <span className="text-muted-foreground line-clamp-2 text-xs">
    {parts.map((part, i) => (
      <span key={i}>
        {i > 0 && " · "}
        <Text shown={part} />
      </span>
    ))}
  </span>
);

const Text = ({ shown, className }: { shown: Shown; className?: string }) => (
  <span lang={shown.lang} className={className}>
    {shown.text}
  </span>
);
