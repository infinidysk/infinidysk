// The test pages check English text, so they run in English whatever this browser prefers. Import this file first:
// `english-first.ts` stores English, `../src/i18n.ts` reads it, and then the developer's own choice goes back, so the
// app on the same origin keeps it.
import { previous } from "./english-first.ts";
import "../src/i18n.ts";

if (previous === null) localStorage.removeItem("language");
else localStorage.setItem("language", previous);
