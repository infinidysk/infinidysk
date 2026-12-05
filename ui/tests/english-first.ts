// Stores English as the language choice before `../src/i18n.ts` reads it. Only `english.ts` imports this file.
// The key is `KEY` in `../src/i18n.ts`; importing it from there would run i18n.ts before the choice is stored.
const KEY = "language";

/** The developer's own choice, which `english.ts` puts back. */
export const previous = localStorage.getItem(KEY);
localStorage.setItem(KEY, "en");
