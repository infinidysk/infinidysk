import i18next, { type BackendModule, type ParseKeys, type ResourceKey } from "i18next";
import { initReactI18next } from "react-i18next";
import { num } from "./format";
import en from "./locales/en/translation.json";

/** The languages the UI ships. English is in the bundle; every other tag needs `locales/<tag>/translation.json`. */
export const languages = ["en", "de"];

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

/** The stored choice, else the first browser language the UI ships, else English. */
function language(): string {
  const stored = localStorage.getItem(KEY);
  // `cimode` is i18next's own language that shows the message IDs.
  if (stored != null && (languages.includes(stored) || stored === "cimode")) return stored;
  for (const tag of navigator.languages) {
    // Some browsers report `de_DE`.
    const wanted = tag.replaceAll("_", "-").toLowerCase();
    const match =
      languages.find((known) => known.toLowerCase() === wanted) ?? languages.find((known) => base(known.toLowerCase()) === base(wanted));
    if (match) return match;
  }
  return "en";
}

/** Loads the catalog of a language that is not in the bundle, when that language is in use. */
const backend: BackendModule = {
  type: "backend",
  callbackApi: false,
  init() {},
  read: (tag: string) => catalogs[`./locales/${tag}/translation.json`]?.(),
};

// A catalog that fails to load leaves the page in English, so `lang` follows what is shown.
i18next.on("languageChanged", () => {
  document.documentElement.lang = i18next.resolvedLanguage ?? "en";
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
    supportedLngs: languages,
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
