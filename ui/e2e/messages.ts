// The English text of a message, by its ID in the catalog the UI ships. A test names a
// control the way a component does, `msg("auth.submit.setup")`, so a wording fix in the
// catalog changes no test, and a removed or renamed key fails here with its name.

import { readFileSync } from "node:fs";
import { createInstance } from "i18next";
import type { MessageKey } from "../src/i18n";

const catalog = new URL("../src/locales/en/translation.json", import.meta.url);
const i18n = createInstance();
await i18n.init({
  lng: "en",
  resources: { en: { translation: JSON.parse(readFileSync(catalog, "utf8")) } },
  interpolation: { escapeValue: false },
});

export function msg(key: string, values: Record<string, unknown> = {}): string {
  if (!i18n.exists(key, values)) throw new Error(`no message "${key}" in the English catalog`);
  return i18n.t(key as MessageKey, values);
}

/** A message a component shows through `<Trans>`, without its tags: "Type <code>x</code>" reads "Type x". */
export function msgText(key: string, values: Record<string, unknown> = {}): string {
  let text = msg(key, values);
  let before: string;
  // Again until nothing changes: taking a tag out of "<<b>b>" leaves a new one behind.
  do {
    before = text;
    text = text.replace(/<\/?[a-z_]+ ?\/?>/g, "");
  } while (text !== before);
  return text;
}
