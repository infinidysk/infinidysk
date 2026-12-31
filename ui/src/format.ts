// Every number, size, duration and date the UI shows is formatted here, so that one place decides the locale.
// Counts use `num()`, a measured value before a unit uses `fixed()` or a helper built on it, sizes use `bytes()`.

/** The locale for counts, dates and relative times; `undefined` is the browser's. */
let counts: string | undefined;
/** The decimal separator of sizes and measured values. */
let decimal = ".";
let grouped: Intl.NumberFormat;
let relative: Intl.RelativeTimeFormat;

/**
 * The one locale decision. `forCounts` formats counts, dates and relative times, `forMeasures` gives sizes and
 * measured values their decimal separator. Call it before the app renders; the tags must be ones `Intl` accepts.
 */
export function setLocale(forCounts: string | undefined, forMeasures: string) {
  // Build everything first: a tag `Intl` rejects throws here and leaves the previous locale whole.
  const nextGrouped = new Intl.NumberFormat(forCounts);
  const nextRelative = new Intl.RelativeTimeFormat(forCounts, { numeric: "auto" });
  const nextDecimal = new Intl.NumberFormat(forMeasures).formatToParts(1.5).find((part) => part.type === "decimal")?.value ?? ".";
  counts = forCounts;
  grouped = nextGrouped;
  relative = nextRelative;
  decimal = nextDecimal;
}

// English: counts and dates in the browser's locale, sizes with a decimal point. `i18n.ts` calls `setLocale()` again,
// before the app renders, when the page uses another language.
setLocale(undefined, "en");

/** A count ("1,234 files"): digit grouping, in the locale for counts. */
export function num(n: number): string {
  return grouped.format(n);
}

/**
 * A measured value before a unit ("1234.5 s", "63 MB/s"): `digits` decimals and no digit grouping.
 * `trim` drops trailing zeros ("23.976 fps", "24 fps").
 */
export function fixed(n: number, digits = 0, trim = false): string {
  // `toFixed`, not `Intl`: it never groups digits, and `Intl` rounds 0.35 up to "0.4" where this gives "0.3".
  const text = trim ? String(Number(n.toFixed(digits))) : n.toFixed(digits);
  return decimal === "." ? text : text.replace(".", decimal);
}

/**
 * A number the user typed, read with the decimal separator `fixed()` and `bytes()` show. NaN when it is not one.
 * Digit grouping is not read: `fixed()` never shows it, and in German "1.5" stays 1.5 instead of becoming 15.
 */
export function typedNumber(text: string): number {
  return Number.parseFloat(text.replace(decimal, "."));
}

/**
 * Exact bytes of a decimal size the user typed in a unit of `10^digits` bytes (6 for MB): "1.5" MB is 1500000. Read
 * with the decimal separator `bytes()` shows, or a point, like `typedNumber()`. `undefined` for anything else, a value
 * finer than a byte, or one past the largest exact integer (2^53 - 1).
 */
export function typedBytes(text: string, digits: number): number | undefined {
  const match = /^(\d*)(?:\.(\d*))?$/.exec(text.trim().replace(decimal, "."));
  const whole = match?.[1] ?? "";
  const part = match?.[2] ?? "";
  if (!match || (whole === "" && part === "") || part.length > digits) return undefined;
  // Whole numbers below 2^53 multiply and add exactly; the first check keeps the product below it.
  const unit = 10 ** digits;
  const units = Number(whole || "0");
  if (units > Math.floor(Number.MAX_SAFE_INTEGER / unit)) return undefined;
  const value = units * unit + Number(part.padEnd(digits, "0") || "0");
  return value <= Number.MAX_SAFE_INTEGER ? value : undefined;
}

// The no-break spaces some locales group digits with (fr: U+202F, ru and sv: U+00A0); a keyboard types U+0020.
const spaces = /[\u00a0\u202f]/g;

/** Whether `typed` is the count `n`: the plain digits of the prompt, or the count as `num()` shows it. */
export function typedCount(typed: string, n: number): boolean {
  const text = typed.trim().replace(spaces, " ");
  return text === String(n) || text === num(n).replace(spaces, " ");
}

/** "45%" for a value in percent. */
export function pct(value: number, digits = 0): string {
  return `${fixed(value, digits)}%`;
}

/** `part` of `whole` as a share: "12%", two decimals below 10 ("3.25%"), "<0.01%", or "–" without a whole. */
export function share(part: number, whole: number): string {
  if (whole <= 0) return "–";
  const p = (part / whole) * 100;
  return p > 0 && p < 0.01 ? `<${pct(0.01, 2)}` : pct(p, p >= 10 || p === 0 ? 0 : 2);
}

const units = ["B", "KB", "MB", "GB", "TB"];

/** `compact` drops the decimal from 10 up (83 GB, but still 1.4 TB). */
export function bytes(n: number, compact = false): string {
  let i = 0;
  while (n >= 1000 && i < units.length - 1) {
    n /= 1000;
    i++;
  }
  return `${fixed(n, i === 0 || (compact && n >= 9.95) ? 0 : 1)} ${units[i]}`;
}

/** Decimal gigabytes, as providers sell quotas ("12.34 GB", "123.4 GB"). */
export function gigabytes(n: number): string {
  return `${fixed(n / 1e9, n < 1e10 ? 2 : 1)} GB`;
}

/** A setting in MB or KB, moved up one unit from 1000 (1250 MB reads "1.25 GB"). Without a unit, the plain value. */
export function setting(value: number, unit?: "KB" | "MB"): string {
  if (!unit) return fixed(value, 3, true);
  return value >= 1000 ? `${fixed(value / 1000, 2, true)} ${unit === "MB" ? "GB" : "MB"}` : `${fixed(value, 3, true)} ${unit}`;
}

/** "1.4 MB/s" for bytes per second. */
export function rate(bps: number, compact = false): string {
  return `${bytes(bps, compact)}/s`;
}

/** "63.0 MB/s" for a rate already in MB/s. */
export function mbps(mbPerSecond: number, digits = 1, trim = false): string {
  return `${fixed(mbPerSecond, digits, trim)} MB/s`;
}

/** "59 min 59 s" or "1 h 0 min". Whole seconds: a fraction rounds first, so 3599.9996 reads "1 h 0 min", not "59 min 60 s". */
export function duration(seconds: number): string {
  const s = Math.round(seconds);
  if (s < 60) return `${fixed(s)} s`;
  const m = Math.floor(s / 60);
  return m < 60 ? `${fixed(m)} min ${fixed(s % 60)} s` : `${fixed(Math.floor(m / 60))} h ${fixed(m % 60)} min`;
}

/** A long time in its largest unit: "2.5 d", "3.4 h", "12 min", "40 s". */
export function longDuration(ms: number): string {
  const h = ms / 3_600_000;
  if (h >= 48) return `${fixed(h / 24, 1)} d`;
  if (h >= 1) return `${fixed(h, 1)} h`;
  return ms >= 60_000 ? `${fixed(Math.round(ms / 60_000))} min` : `${fixed(Math.round(ms / 1000))} s`;
}

/** "0.4 s" for milliseconds. */
export function seconds(ms: number, digits = 1): string {
  return `${fixed(ms / 1000, digits)} s`;
}

/** "12 ms" for whole milliseconds. Cached and local reads round down to 0 and read "<1 ms". */
export function millis(ms: number): string {
  return ms < 1 ? "<1 ms" : `${fixed(ms, 3, true)} ms`;
}

/** "12.3 ms" or "4.1 s" for nanoseconds. */
export function nanos(ns: number): string {
  const ms = ns / 1e6;
  return ms >= 10_000 ? seconds(ms) : `${fixed(ms, ms < 10 ? 1 : 0)} ms`;
}

/** A position in a video: "4:05" or "1:04:05", "–" when unknown. */
export function timecode(seconds: number): string {
  if (!Number.isFinite(seconds)) return "–";
  const s = Math.floor(seconds);
  const h = Math.floor(s / 3600);
  const mm = String(Math.floor((s % 3600) / 60)).padStart(h ? 2 : 1, "0");
  return `${h ? `${h}:` : ""}${mm}:${String(s % 60).padStart(2, "0")}`;
}

const steps: [Intl.RelativeTimeFormatUnit, number][] = [
  ["second", 60],
  ["minute", 60],
  ["hour", 24],
  ["day", 30],
  ["month", 12],
  ["year", Infinity],
];

/** "3 minutes ago" for Unix milliseconds. */
export function ago(ms: number): string {
  let delta = (ms - Date.now()) / 1000;
  for (const [unit, size] of steps) {
    if (Math.abs(delta) < size) return relative.format(Math.round(delta), unit);
    delta /= size;
  }
  return "";
}

const when = (ms: number, options?: Intl.DateTimeFormatOptions) => new Date(ms).toLocaleString(counts, options);

/** "10/23/2026, 3:52:07 PM": the full timestamp, for tooltips. */
export function stamp(ms: number): string {
  return when(ms);
}

/** "Oct 23, 2026, 3:52 PM": the visible date format in settings. */
export function day(ms: number): string {
  return when(ms, { dateStyle: "medium", timeStyle: "short" });
}

/** "Oct 23, 2026". `utc` is for a day the server counts in UTC. */
export function date(ms: number, utc = false): string {
  return when(ms, { dateStyle: "medium", timeZone: utc ? "UTC" : undefined });
}

/** "Oct 23", for a day the server counts in UTC. */
export function monthDay(ms: number): string {
  return when(ms, { month: "short", day: "numeric", timeZone: "UTC" });
}

/** "3:52:07 PM". */
export function time(ms: number): string {
  return new Date(ms).toLocaleTimeString(counts);
}

/** When something on screen was last true: "3:52:07 PM", or with its date when that was not today. */
export function lastTime(ms: number): string {
  return new Date(ms).toDateString() === new Date().toDateString() ? time(ms) : stamp(ms);
}

/** "03:52:07 PM": a time of day at a fixed width, for rows under each other. */
export function clock(ms: number): string {
  return when(ms, { hour: "2-digit", minute: "2-digit", second: "2-digit" });
}

/** A server wall-clock time (`*_local`, no zone) as "03:00 AM", or "Fri 03:00 AM" with `weekday`. */
export function wallClock(local: string, weekday = false): string {
  // Read as UTC so the browser's zone does not shift it.
  return when(Date.parse(`${local}Z`), { weekday: weekday ? "short" : undefined, hour: "2-digit", minute: "2-digit", timeZone: "UTC" });
}

/**
 * The start of a chart bucket of `bucketMs`: "Oct 23, 03:00 PM", or the date for a day or longer. A bucket longer than a
 * day is a week, and the caller words it ("Week of Oct 23, 2026"), because this file holds no text.
 */
export function bucketTime(ts: number, bucketMs: number): string {
  return bucketMs >= 86_400_000 ? date(ts) : when(ts, { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" });
}

/** The channel of an unreleased build name (`edge-20261203.1530` → `Edge`); the server checks the form. */
export function buildChannel(build: string): string {
  const [channel = ""] = build.split("-");
  return channel.charAt(0).toUpperCase() + channel.slice(1);
}
