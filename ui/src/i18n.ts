import i18next, { type BackendModule, type ParseKeys, type ResourceKey } from "i18next";
import { initReactI18next } from "react-i18next";
import { num, setLocale } from "./format";
import en from "./locales/en/translation.json";

/** A language the UI ships. */
interface Language {
  tag: string;
  /** Its name in its own language; the picker shows it as is, not as a message. */
  name: string;
  /** Offered in the picker, but never chosen from the browser language. */
  optIn?: boolean;
  /** The locale for counts, dates and measures, whatever the browser language is. */
  numbers?: string;
}

/**
 * The languages the UI ships. English is in the bundle; every other tag needs `locales/<tag>/translation.json`.
 * English (Straya) is a joke language: a partial catalog over English, with a private-use tag so a real `en-AU`
 * browser never matches it (DESIGN.md › Translations).
 */
export const languages: readonly Language[] = [
  { tag: "en", name: "English" },
  { tag: "de", name: "Deutsch" },
  { tag: "en-AU-x-straya", name: "English (Straya)", optIn: true, numbers: "en-AU" },
];

const tags: string[] = languages.map((l) => l.tag);
/** The tags the browser language may choose. */
const browserChoices: string[] = languages.filter((l) => !l.optIn).map((l) => l.tag);

/** The ID of a message in the English catalog. Lookup tables hold IDs, and the component calls `t()` when it renders. */
export type MessageKey = ParseKeys;

declare module "i18next" {
  interface CustomTypeOptions {
    resources: { translation: typeof en };
  }
}

const KEY = "language";
const catalogs = import.meta.glob<ResourceKey>(["./locales/*/translation.json", "!./locales/en/translation.json"], {
  import: "default",
});

const base = (tag: string) => tag.split("-")[0];

/** The browser languages, as tags `Intl` reads. Some browsers report `de_DE`. */
const browserTags = () => navigator.languages.map((tag) => tag.replaceAll("_", "-"));

/** The language stored in this browser, or `undefined` when the UI follows the browser. */
export function storedLanguage(): string | undefined {
  const stored = localStorage.getItem(KEY);
  // `cimode` is i18next's own language that shows the message IDs; it is set in the console only.
  return stored != null && (tags.includes(stored) || stored === "cimode") ? stored : undefined;
}

/**
 * Stores the choice (`undefined` follows the browser again) and reloads, so the whole page uses the new language.
 * False when the browser refuses to store it (storage full or blocked); the page then stays as it is.
 */
export function setLanguage(tag: string | undefined): boolean {
  try {
    if (tag === undefined) localStorage.removeItem(KEY);
    else localStorage.setItem(KEY, tag);
  } catch {
    return false;
  }
  window.location.reload();
  return true;
}

/** The first browser language the UI ships (opt-in languages aside), else English: what "Same as the browser" shows. */
export function browserLanguage(): string {
  for (const tag of browserTags()) {
    const wanted = tag.toLowerCase();
    const match =
      browserChoices.find((known) => known.toLowerCase() === wanted) ??
      browserChoices.find((known) => base(known.toLowerCase()) === base(wanted));
    if (match) return match;
  }
  return "en";
}

/** The stored choice, else the browser's. */
function language(): string {
  return storedLanguage() ?? browserLanguage();
}

/**
 * Numbers follow the language shown. English keeps counts in the browser's locale and sizes with a decimal point.
 * Another language uses the browser language of the same tag, else the first of the same base language (`de-CH` for a
 * Swiss browser), else its own tag, for both; so an English browser that picks Deutsch still gets German numbers.
 * A language with its own `numbers` locale uses it whatever the browser language is.
 */
function numbersFor(lng: string) {
  if (lng === "en" || lng === "cimode") {
    setLocale(undefined, "en");
    return;
  }
  const fixedLocale = languages.find((l) => l.tag === lng)?.numbers;
  if (fixedLocale) {
    setLocale(fixedLocale, fixedLocale);
    return;
  }
  const wanted = lng.toLowerCase();
  const browser = browserTags();
  const tag =
    browser.find((t) => t.toLowerCase() === wanted) ?? browser.find((t) => base(t.toLowerCase()) === base(wanted)) ?? lng;
  try {
    setLocale(tag, tag);
  } catch {
    // A browser tag `Intl` rejects: the language tag itself always works.
    setLocale(lng, lng);
  }
}

/** Loads the catalog of a language that is not in the bundle, when that language is in use. */
const backend: BackendModule = {
  type: "backend",
  callbackApi: false,
  init() {},
  read: (tag: string) => catalogs[`./locales/${tag}/translation.json`]?.(),
};

// A catalog that fails to load leaves the page in English, so `lang` and numbers follow what is shown. This runs
// before `ready` settles, so before the app renders.
i18next.on("languageChanged", () => {
  const shown = i18next.resolvedLanguage ?? "en";
  document.documentElement.lang = shown;
  numbersFor(shown);
});

/**
 * Settles once the catalog of the language in use is loaded, or failed to load and left English. Render after it:
 * `useTranslation` suspends until then, and parts of the page sit outside a `Suspense` boundary.
 */
export const ready = i18next
  .use(backend)
  .use(initReactI18next)
  .init({
    lng: language(),
    fallbackLng: "en",
    supportedLngs: tags,
    resources: { en: { translation: en } },
    partialBundledLanguages: true,
    // English needs no loading, so its text is ready as soon as this module is (the test pages rely on this).
    initAsync: false,
    // A translation nobody filled in yet shows the English text.
    returnEmptyString: false,
    // React escapes what it renders.
    interpolation: { escapeValue: false },
    // In `<Trans>`, only the tags the component names become elements; a catalog cannot add its own.
    react: { transSupportBasicHtmlNodes: false },
  });

// `{{count, number}}` in a message shows the number as `num()` does everywhere else, so `format.ts` stays the one
// place that decides the locale. The built-in format would use the language of the page instead.
i18next.services.formatter?.add("number", (value: number) => num(value));

export default i18next;
