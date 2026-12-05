import { defineConfig, recommendedAcceptedAttributes } from "i18next-cli";

// The checks behind `npm run i18n` (DESIGN.md › Translations). They read the English catalog only, so a feature
// never waits for a translation, and they never write a file.
export default defineConfig({
  locales: ["en"],
  extract: {
    input: ["src/**/*.{ts,tsx}"],
    output: "src/locales/{{language}}/{{namespace}}.json",
    // A new English key is never written into another language as an empty entry.
    omitMissingKeys: true,
  },
  lint: {
    // Our own components count too, with the props that carry their text.
    acceptedTags: "all",
    acceptedAttributes: [...recommendedAcceptedAttributes, "hint", "message", "confirm", "submit", "empty", "add", "expected"],
    // Files whose text is not converted to message IDs yet. A conversion deletes its files from this list.
    ignore: [
      "src/auth.tsx",
      "src/backups.tsx",
      "src/components/ui/dialog.tsx",
      "src/components/ui/sheet.tsx",
      "src/database.tsx",
      "src/library.tsx",
      "src/maintenance.tsx",
      "src/pages/arr.tsx",
      "src/pages/explorer.tsx",
      "src/pages/health.tsx",
      "src/pages/overview.tsx",
      "src/pages/performance.tsx",
      "src/pages/player.tsx",
      "src/pages/provider-proxy.tsx",
      "src/pages/provider-sheet.tsx",
      "src/pages/provider-test-dialog.tsx",
      "src/pages/providers.tsx",
      "src/pages/queue.tsx",
      "src/pages/settings.tsx",
      "src/pages/stats.tsx",
      "src/pages/system.tsx",
      "src/pages/traces.tsx",
      "src/par2.tsx",
      "src/update.tsx",
    ],
  },
});
