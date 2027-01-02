// The settings search index in `src/settings-index.ts` is pure, so Node runs it as it is: `npm test`.
import assert from "node:assert/strict";
import { test } from "node:test";
import { createInstance } from "i18next";
import type { Schemas } from "../src/api/client";
import german from "../src/locales/de/translation.json" with { type: "json" };
import english from "../src/locales/en/translation.json" with { type: "json" };
import * as index from "../src/settings-index.ts";

const i18n = createInstance();
await i18n.init({
  lng: "de",
  fallbackLng: "en",
  returnEmptyString: false,
  resources: { en: { translation: english }, de: { translation: german } },
});
// As `settings-search.tsx` reads them.
const read =
  (language: string): index.ReadMessage =>
  (key) =>
    i18n.getFixedT(language)(key, { skipInterpolation: true, count: 2 });

type Experiments = { offered?: boolean; on?: boolean; bucket?: boolean; restart?: boolean };
const view = ({ offered = true, on = false, bucket = false, restart = false }: Experiments = {}) =>
  ({
    // The server names its experiments, so this text is not in the catalog.
    experiments: offered ? [{ name: "par2-bucket", title: "Keep repairs in a bucket", description: "Unfinished." }] : [],
    env_experiments: [],
    restart_required: restart,
    settings: { experiments: on ? ["par2-bucket"] : [], par2_bucket: { enabled: bucket } },
  }) as unknown as Schemas["SettingsView"];

const all = (experiments?: Experiments, language = "en") => index.entries(view(experiments), [read(language), read("en")]);
const keys = (entries: index.Entry[]) => entries.map((entry) => entry.key);
const find = (typed: string, experiments?: Experiments, language?: string) => keys(index.search(all(experiments, language), typed));
const includes = (found: string[], ...wanted: string[]) => assert.deepEqual(wanted.filter((key) => !found.includes(key)), [], found.join(", "));

test("nothing typed lists every category with its settings, in the order of the pages", () => {
  const found = all();
  assert.deepEqual(index.search(found, "  "), found);
  assert.deepEqual([...new Set(found.map((entry) => entry.category))].length, index.categories.length);
  assert.deepEqual(keys(found).slice(0, 3), ["providers", "network.provider_proxy.enabled", "debrid"]);
  assert.equal(new Set(keys(found)).size, found.length, "every entry has its own key");
});

test("what people look for finds the setting that does it", () => {
  includes(find("retention"), "queue.history_retention_days", "queue.nzb_retention_days");
  includes(find("delete"), "webdav.client_delete", "remove-unlinked", "remove-unread-downloads", "remove-dead-links");
  // The fields of a sheet are found as their category.
  includes(find("pipeline depth"), "providers");
  // The name of the Usenet page before 2.6.0.
  assert.equal(find("providers")[0], "providers");
  includes(find("run daily dead links"), "remove-dead-links");
  includes(find("sonarr"), "arr", "download-client");
  includes(find("max connections"), "providers");
  assert.equal(find("webhook")[0], "notifications");
  assert.equal(find("change password")[0], "password");
  assert.deepEqual(find("SABnzbd user-agent"), ["queue.nzb_user_agent"]);
  assert.equal(find("sabnzbd api key")[0], "sab.api_key");
});

test("the words may match different texts of a setting, but all have to match", () => {
  assert.deepEqual(find("1.x timestamps"), ["mount.epoch_times"]);
  assert.equal(find("webdav password")[0], "webdav.password");
  assert.deepEqual(find("retention unicorn"), []);
});

test("a setting path finds its setting, or what holds it when it has no place of its own", () => {
  assert.deepEqual(find("queue.history_retention_days"), ["queue.history_retention_days"]);
  assert.deepEqual(find("network.provider_proxy.port"), ["network.provider_proxy.enabled"]);
  assert.deepEqual(find("arr_instances"), ["arr"]);
  assert.deepEqual(find("holyarrs"), ["arr"]);
  assert.deepEqual(find("scryer"), ["arr"]);
  const paths = Object.entries(index.rows).filter(([path, row]) => path.includes(".") && row !== null);
  assert.deepEqual(paths.filter(([path]) => find(path, { on: true }).length === 0), [], "every path finds something");
});

test("the start of a label comes first, then its later words, search words and hints, and a part of a word late", () => {
  const found = find("read");
  const ranked = [
    "performance.read_ahead_mb", // Read-ahead per file
    "performance.fuse_max_readahead_kb", // Mount read-ahead
    "webdav.client_delete", // the search word "read-only"
    "performance.preset", // "Deeper read-ahead", about a choice
  ];
  assert.deepEqual(found.filter((key) => ranked.includes(key)), ranked);
  const part = find("load");
  assert.ok(part.includes("remove-unread-downloads") && part.includes("webdav.client_delete"), part.join(", "));
  assert.ok(part.indexOf("remove-unread-downloads") < part.indexOf("webdav.client_delete"), "downLOADs in a label, then in a hint");
  // Part of a word in a label comes before a whole word in a hint: "Arbeitsspeicher-Cache", then what mentions "Speicher".
  const german = find("speicher", {}, "de");
  includes(german, "performance.memory_cache_enabled", "providers", "database");
  assert.ok(german.indexOf("performance.memory_cache_enabled") < german.indexOf("providers"), german.join(", "));
  // Not the many "imPORT"s first, but what has a port. Of equal matches the category comes first.
  assert.deepEqual(find("port").slice(0, 3), ["providers", "webdav", "download-client"]);
  assert.equal(find("sabnzbd")[0], "download-client");
  // The hint of a category is a hint, not a name.
  assert.equal(find("repair")[0], "health.par2_repair");
  assert.equal(find("miss")[0], "health.auto_repair");
});

test("a result says why it was found, unless its label and place show it", () => {
  const why = (key: string, typed: string, language?: string) => {
    const found = index.reason(all({}, language).find((entry) => entry.key === key)!, typed);
    return found && [found.within?.text, found.text];
  };
  assert.deepEqual(why("providers", "max connections"), ["In each provider", "Connections"]);
  assert.deepEqual(why("arr", "holyarrs"), ["In each instance", "HolyArrs library"]);
  assert.deepEqual(why("download-client", "port"), [undefined, "Port"]);
  assert.match(why("performance.fuse_max_readahead_kb", "docker")![1]!, /Docker/);
  assert.equal(why("webdav.password", "webdav password"), undefined);
  // Only a search word has it, and no page shows those.
  assert.equal(why("performance.disk_cache_enabled", "ssd"), undefined);
  // A sentence with a placeholder does not read well without its value.
  assert.ok(!all().some((entry) => entry.sentences.some((sentence) => /[{}<>]/.test(sentence.text))));
  // An English word on a translated page.
  const english = index.reason(all({}, "de").find((entry) => entry.key === "webdav.password")!, "password");
  assert.deepEqual([english?.text, english?.lang], ["Password", "en"]);
  assert.equal(why("performance.preset", "preset balanced", "de")?.[1], "Balanced");
  // The line shows the sheet too, so its words count, in each language.
  assert.deepEqual(why("providers", "provider port"), ["In each provider", "Port"]);
  assert.equal(why("providers", "provider port", "de")?.[1], "Port");
  assert.equal(why("experiment-par2-bucket", "experiments", "de")?.[1], "Experiments");
  assert.equal(why("par2_bucket.endpoint", "experiments", "de")?.[1], "Experiments");
  // The page it belongs to, when the result leads to an experiment instead.
  assert.deepEqual(why("par2_bucket.endpoint", "health"), [undefined, "Health monitoring"]);
});

test("a very long text does not fail", () => {
  assert.deepEqual(find("retention ".repeat(200_000)), find("retention"));
});

test("equal matches keep the order of the pages", () => {
  const order = keys(all());
  const passwords = find("password").slice(0, 2);
  assert.deepEqual(passwords, ["webdav.password", "password"]);
  const cache = find("disk cache").filter((key) => key.startsWith("performance.disk_cache"));
  const tied = cache.slice(1);
  assert.equal(cache[0], "performance.disk_cache_enabled");
  assert.deepEqual(tied, [...tied].sort((a, b) => order.indexOf(a) - order.indexOf(b)));
});

test("tags and placeholders are not searched, and a plural text is", () => {
  // `<code>/metrics</code>` in the hint of Prometheus metrics.
  includes(find("/metrics"), "metrics.prometheus");
  assert.ok(!find("code").includes("metrics.prometheus"));
  // "{{days}} days since last read." has a plural form.
  includes(find("days since last read"), "performance.disk_cache_max_age_hours");
  assert.deepEqual(find("{{days}}"), []);
});

test("a translated page finds a setting by its own words and by English ones, whatever the accents", () => {
  const label = (language: string) => all({}, language).find((entry) => entry.key === "queue.concurrency")!.label.text;
  assert.notEqual(label("de"), label("en"));
  includes(find("retention", {}, "de"), "queue.history_retention_days");
  const accented = all({}, "de").find((entry) => entry.id && /[äöü]/.test(entry.label.text))!;
  const word = accented.label.text.split(/\s/).find((part) => /[äöü]/.test(part))!;
  includes(find(word, {}, "de"), accented.key);
  includes(find(word.normalize("NFD").replace(/\p{M}/gu, "").toUpperCase(), {}, "de"), accented.key);
});

test("a repair bucket setting leads to its experiment until it is on", () => {
  const entry = (key: string, experiments: Experiments) => all(experiments).find((e) => e.key === key);
  const off = entry("par2_bucket.endpoint", {});
  assert.equal(off?.category, "experiments");
  assert.equal(off?.id, "experiment-par2-bucket");
  assert.deepEqual(off?.place.at(-1), { text: "Keep repairs in a bucket", lang: "en" });
  assert.equal(entry("fetch-recovery-data", {})?.category, "experiments");

  assert.equal(entry("par2_bucket.endpoint", { on: true })?.category, "health");
  assert.equal(entry("fetch-recovery-data", { on: true })?.category, "maintenance");
  // A bucket in use keeps its settings when the experiment goes off, but its job does not run.
  assert.equal(entry("par2_bucket.endpoint", { bucket: true })?.category, "health");
  assert.equal(entry("fetch-recovery-data", { bucket: true })?.category, "experiments");

  // A new choice waits for a restart: the settings show, the job does not.
  assert.equal(entry("par2_bucket.endpoint", { on: true, restart: true })?.category, "health");
  assert.equal(entry("fetch-recovery-data", { on: true, restart: true })?.category, "experiments");
  // Unless the server has the job already, and something else needs the restart.
  const due = view({ on: true, restart: true });
  const job = (jobs: Schemas["MaintenanceJob"][]) =>
    index.entries(due, [read("en"), read("en")], jobs).find((e) => e.key === "maintenance.recovery_download_mb")?.category;
  assert.equal(job(["remove-unlinked", "fetch-recovery-data"]), "maintenance");
  assert.equal(job(["remove-unlinked"]), "experiments");
  // What leads there is found by it, and listed with it.
  includes(find("experiments bucket endpoint"), "par2_bucket.endpoint");
  const places = all().map((e) => e.category);
  assert.equal(places.filter((category, i) => category !== places[i - 1]).length, index.categories.length);

  // A server without the experiment has none of it.
  assert.equal(entry("par2_bucket.endpoint", { offered: false }), undefined);
  assert.equal(entry("maintenance.recovery_download_mb", { offered: false }), undefined);
});

test("a link goes to its control, then to the control that shows it", () => {
  assert.deepEqual(index.linkPlaces("webdav", "rclone-rc-url"), ["rclone-rc-url", "rclone-rc-enabled"]);
  assert.deepEqual(index.linkPlaces("experiments", "experiment-par2-bucket"), ["experiment-par2-bucket"]);
  assert.deepEqual(index.linkPlaces("mount", "rclone-rc-url"), []);
  assert.deepEqual(index.linkPlaces("webdav", ""), []);
});
