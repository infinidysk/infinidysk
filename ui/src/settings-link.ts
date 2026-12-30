import { useEffect } from "react";
import { useLocation } from "react-router";
import { linkPlaces, type Slug } from "./settings-index";
import { focusSetting } from "./ui";

/** The history state of a link to a whole category, so its title takes the focus. */
export const TO_TITLE = { settings: "title" };

/** The keys that went down since the last call of `dropRepeats`. */
const pressed = new Set<string>();
const drop = (event: KeyboardEvent) => {
  if (!event.repeat) return void pressed.add(event.code);
  if (pressed.has(event.code)) return;
  event.preventDefault();
  event.stopImmediatePropagation();
};

/**
 * Call it when the focus is about to move. The key that chose the way there, or an arrow, may still be down, and its
 * repeats would press the switch, submit the form or move the slider there. A key works again once it goes down anew.
 */
export function dropRepeats() {
  pressed.clear();
  addEventListener("keydown", drop, true);
}

/** What tells that the user went on by themselves. */
const INPUTS = ["pointerdown", "keydown", "wheel"] as const;

/**
 * Moves the focus to the setting the address names, `/settings/<category>#<control>`. The one owner of that focus: a
 * group only opens itself, and a dialog that closes leaves the focus alone once it is here.
 *
 * The control may come later, when its page has loaded or its group opens. So this tries again whenever the page
 * changes, until the focus has landed. What loads after that can push the control away, so it is brought back until the
 * user goes on. While the control is not on the page, the title of the category holds the focus. It stays there when
 * this install does not have the control.
 */
export function useSettingLink(category: Slug | undefined) {
  const { hash, key, state } = useLocation();
  useEffect(() => {
    const places = linkPlaces(category, hash.slice(1));
    if (places.length === 0 && (state as typeof TO_TITLE | null)?.settings !== TO_TITLE.settings) return;
    dropRepeats();
    let title: HTMLElement | null = null;
    let landed: Element | null = null;
    let frame = 0;
    /** How far down the page the control is, however far that is scrolled. */
    let place = 0;

    const stop = () => {
      cancelAnimationFrame(frame);
      observer.disconnect();
      for (const input of INPUTS) removeEventListener(input, stop, true);
    };
    const go = (id: string) => {
      const took = focusSetting(id);
      place = document.activeElement!.getBoundingClientRect().top + scrollY;
      return took;
    };
    const land = () => {
      const active = document.activeElement;
      // A refresh turned the control off or took it away. Go again, as for a new link.
      if (landed && (active === document.body || landed.matches(":disabled"))) landed = title = null;
      const holder = landed ?? title;
      // Something else took the focus.
      if (holder && active !== holder && active !== document.body) return stop();
      const id = places.find((name) => document.getElementById(name));
      if (landed) {
        const { top } = landed.getBoundingClientRect();
        const pushed = Math.abs(top + scrollY - place) > 1;
        place = top + scrollY;
        if (id && pushed) go(id);
        // The user scrolled away. A drag of the scroll bar does that without an input event.
        else if (top < 0 || top > innerHeight) stop();
        return;
      }
      if (id) {
        // In a closed group the focus does not take, and the group opens next.
        if (!go(id)) return;
        // After an edit of the address the browser goes to the control too. It scrolls it behind the top bar, and drops
        // the focus when the control cannot have it.
        landed = document.activeElement;
        frame = requestAnimationFrame(() => [landed, document.body].includes(document.activeElement) && go(id));
        return;
      }
      if (title?.isConnected) return;
      const heading = document.querySelector<HTMLElement>('main [data-slot="section-title"]');
      heading?.focus({ preventScroll: true, focusVisible: true });
      // A dialog that is still closing keeps the focus. The page changes again when it is gone.
      if (!heading || document.activeElement !== heading) return;
      heading.scrollIntoView({ block: "nearest" });
      title = heading;
      if (places.length === 0) stop();
    };

    const observer = new MutationObserver(land);
    observer.observe(document.body, { childList: true, subtree: true, attributeFilter: ["data-state", "disabled"] });
    for (const input of INPUTS) addEventListener(input, stop, { capture: true, passive: true });
    land();
    return stop;
  }, [category, hash, key, state]);
}
