// `i18next-cli extract` adds a missing key to the English catalog with the message ID as its text, and its own checks
// accept that text. This check does not, and it rejects tags that lose their text: `npm run i18n`.
import assert from "node:assert/strict";
import { test } from "node:test";
import english from "../src/locales/en/translation.json" with { type: "json" };

type Catalog = { [name: string]: string | Catalog };

/** The keys whose text is their own message ID. A plural form counts with and without its suffix. */
function idsAsText(catalog: Catalog, prefix = ""): string[] {
  return Object.entries(catalog).flatMap(([name, value]) => {
    const key = prefix + name;
    if (typeof value !== "string") return idsAsText(value, `${key}.`);
    return value === key || value === key.replace(/_(zero|one|two|few|many|other)$/, "") ? [key] : [];
  });
}

test("a message ID as text is found for ordinary and plural keys", () => {
  const catalog = {
    queue: {
      empty: "queue.empty",
      files_one: "queue.files",
      files_other: "queue.files_other",
      // Real text: a word that is also the key's last part, and an ID inside a sentence.
      paused: "paused",
      hint: "See queue.hint",
    },
  };
  assert.deepEqual(idsAsText(catalog), ["queue.empty", "queue.files_one", "queue.files_other"]);
});

test("no English text is its own message ID", () => {
  assert.deepEqual(idsAsText(english), []);
});

// `<Trans>` reads these names as HTML elements without content, so `<link>text</link>` puts the text outside the link.
const VOID_TAG = /<\/(?:area|base|br|col|embed|hr|img|input|link|meta|param|source|track|wbr)>/i;

test("no English text is inside a tag that cannot hold text", () => {
  const texts = (catalog: Catalog): string[] =>
    Object.values(catalog).flatMap((value) => (typeof value === "string" ? [value] : texts(value)));
  assert.match("Open <link>Settings</link>.", VOID_TAG);
  assert.deepEqual(texts(english).filter((text) => VOID_TAG.test(text)), []);
});
