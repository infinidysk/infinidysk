// Reads the import report the server writes after a 1.x, altmount or Decypharr import. Pure, so Node runs it as it is: `npm test`.

export type ImportReport = {
  counts: { directories: number; files: number; nzbs: number; history: number; queued: number };
  /** `Note: …` lines (1.x), and `  - …` or `    - …` lines with or without a `Notes:` header (altmount, Decypharr). */
  notes: string[];
  /** `Files not carried over`, by reason, with the paths under each reason. */
  skipped: { reason: string; count: number; paths: string[] }[];
  /** `Queued jobs not carried over`, one `path: reason` line each. */
  omitted: string[];
  /** Lines from the counts line on that no rule above reads, such as Decypharr's closing next steps, and altmount's root-folder warning. */
  other: string[];
  /** True only when the report lists nothing left behind and has no other text that might say so. */
  nothingLeftBehind: boolean;
};

const COLLISION = /^Folders named like infinidysk's own root folders: .+; their old paths cannot be served$/;
const COUNTS = /^Imported (\d+) directories, (\d+) files, (\d+) NZBs, (\d+) history rows, (\d+) queued jobs$/;

/**
 * The server sends one text blob: the source's survey (and, for 1.x, its settings), then `Imported`'s `Display` in
 * `crates/import/src/writer.rs`, then text the source adds. Survey and settings lines before the counts line stay in
 * the raw report, as does the `fetched … articles` line under it; only altmount's root-folder warning before it lands in
 * `other`. Every other line lands in one of the fields, so the dialog loses none of it. Returns null when the counts line is missing; the dialog then shows the raw report alone.
 */
export function parseImportReport(text: string): ImportReport | null {
  const lines = text.split("\n");
  const start = lines.findIndex((line) => COUNTS.test(line));
  if (start < 0) return null;
  const notes: string[] = [];
  const skipped: ImportReport["skipped"] = [];
  const omitted: string[] = [];
  const other: string[] = [];
  // Two spaces: altmount's and Decypharr's appended notes. Four: the notes in Decypharr's survey.
  const note = (line: string) => /^Note: (.+)$/.exec(line)?.[1] ?? /^ {2}(?: {2})?- (.+)$/.exec(line)?.[1];
  for (const line of lines.slice(0, start)) {
    const found = note(line);
    if (found !== undefined) notes.push(found);
    // altmount's survey warns that folders named like infinidysk's root folders lose their old paths.
    else if (COLLISION.test(line)) other.push(line.trim());
  }
  let section: "skipped" | "omitted" | undefined;
  let listed = false;
  for (const line of lines.slice(start + 1)) {
    if (!line.trim()) continue;
    if (!line.startsWith("  ")) section = undefined;
    if (section === "skipped") {
      const reason = /^ {2}(\d+): (.+)$/.exec(line);
      const last = skipped.at(-1);
      if (reason) skipped.push({ reason: reason[2]!, count: Number(reason[1]), paths: [] });
      else if (last && line.startsWith("    ")) last.paths.push(line.slice(4));
      else other.push(line.trim());
      continue;
    }
    if (section === "omitted") {
      omitted.push(line.slice(2));
      continue;
    }
    const found = note(line);
    if (found !== undefined) notes.push(found);
    else if (/^Files not carried over: \d+$/.test(line)) [section, listed] = ["skipped", true];
    else if (/^Queued jobs not carried over: \d+$/.test(line)) [section, listed] = ["omitted", true];
    else if (/^ {2}fetched \d+ articles to learn segment sizes$/.test(line)) continue;
    else other.push(line.trim());
  }
  const [, directories, files, nzbs, history, queued] = COUNTS.exec(lines[start]!)!.map(Number);
  return {
    counts: { directories: directories!, files: files!, nzbs: nzbs!, history: history!, queued: queued! },
    notes,
    skipped,
    omitted,
    other,
    nothingLeftBehind: !listed && other.length === 0,
  };
}
