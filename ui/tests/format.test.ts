// The helpers in `src/format.ts` are pure, so Node runs them as they are: `npm test`.
// The English table pins the text the UI showed before the helpers were shared.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as f from "../src/format.ts";

process.env.TZ = "UTC";
const at = Date.UTC(2026, 9, 23, 15, 52, 7);
const DAY = 86_400_000;

test("English: counts group digits, measured values do not", () => {
  f.setLocale("en-US", "en");
  const table: [string, string][] = [
    [f.num(0), "0"],
    [f.num(999), "999"],
    [f.num(1234567), "1,234,567"],
    [f.fixed(1234.5, 1), "1234.5"],
    [f.fixed(1234567), "1234567"],
    [f.fixed(23.976, 3, true), "23.976"],
    [f.fixed(24, 3, true), "24"],
    [f.fixed(1.5, 2, true), "1.5"],
    [f.pct(45), "45%"],
    [f.pct(12.34, 1), "12.3%"],
    [f.pct(1500), "1500%"],
    [f.share(1, 3), "33%"],
    [f.share(1, 30), "3.33%"],
    [f.share(1, 1e6), "<0.01%"],
    [f.share(0, 5), "0%"],
    [f.share(1, 0), "–"],
  ];
  for (const [got, want] of table) assert.equal(got, want);
});

test("English: an exact half rounds as `toFixed` does, not as `Intl` does", () => {
  f.setLocale("en-US", "en");
  // 0.35 is stored just below the half, so it reads 0.3; `Intl` would print 0.4.
  assert.equal(f.seconds(350), "0.3 s");
  assert.equal(f.seconds(450), "0.5 s");
  assert.equal(f.seconds(250), "0.3 s");
  assert.equal(f.fixed(1.005, 2), "1.00");
  assert.equal(f.fixed(2.5), "3");
  assert.equal(f.pct(0.125, 2), "0.13%");
});

test("English: sizes and rates in decimal units", () => {
  f.setLocale("en-US", "en");
  const table: [string, string][] = [
    [f.bytes(0), "0 B"],
    [f.bytes(999), "999 B"],
    [f.bytes(1000), "1.0 KB"],
    [f.bytes(999_949), "999.9 KB"],
    [f.bytes(1_000_000), "1.0 MB"],
    [f.bytes(1.4e12), "1.4 TB"],
    [f.bytes(1e15), "1000.0 TB"],
    [f.bytes(9_949_000_000, true), "9.9 GB"],
    [f.bytes(9_950_000_000, true), "10 GB"],
    [f.bytes(83e9, true), "83 GB"],
    [f.bytes(1.4e12, true), "1.4 TB"],
    [f.bytes(512, true), "512 B"],
    [f.rate(1_400_000), "1.4 MB/s"],
    [f.rate(83e6, true), "83 MB/s"],
    [f.mbps(63), "63.0 MB/s"],
    [f.mbps(63, 3, true), "63 MB/s"],
    [f.gigabytes(1_234_000_000), "1.23 GB"],
    [f.gigabytes(12_340_000_000), "12.3 GB"],
    [f.setting(512, "MB"), "512 MB"],
    [f.setting(1250, "MB"), "1.25 GB"],
    [f.setting(2000, "KB"), "2 MB"],
    [f.setting(64), "64"],
  ];
  for (const [got, want] of table) assert.equal(got, want);
});

test("English: durations", () => {
  f.setLocale("en-US", "en");
  const table: [string, string][] = [
    [f.duration(0), "0 s"],
    [f.duration(59), "59 s"],
    [f.duration(60), "1 min 0 s"],
    [f.duration(3599), "59 min 59 s"],
    [f.duration(3600), "1 h 0 min"],
    [f.duration(90_061), "25 h 1 min"],
    [f.duration(59.6), "1 min 0 s"],
    [f.duration(119.5), "2 min 0 s"],
    [f.duration(3599.9996), "1 h 0 min"],
    [f.longDuration(40_000), "40 s"],
    [f.longDuration(720_000), "12 min"],
    [f.longDuration(3.4 * 3_600_000), "3.4 h"],
    [f.longDuration(60 * 3_600_000), "2.5 d"],
    [f.seconds(1_234_500), "1234.5 s"],
    [f.seconds(12_400, 0), "12 s"],
    [f.millis(0), "<1 ms"],
    [f.millis(12), "12 ms"],
    [f.millis(1234), "1234 ms"],
    [f.nanos(1_234_000), "1.2 ms"],
    [f.nanos(12_340_000), "12 ms"],
    [f.nanos(41e9), "41.0 s"],
    [f.timecode(245), "4:05"],
    [f.timecode(3845), "1:04:05"],
    [f.timecode(Number.NaN), "–"],
  ];
  for (const [got, want] of table) assert.equal(got, want);
});

test("English: dates and times", () => {
  f.setLocale("en-US", "en");
  // `\s`: ICU puts a narrow no-break space before AM and PM.
  assert.match(f.stamp(at), /^10\/23\/2026, 3:52:07\sPM$/);
  assert.match(f.day(at), /^Oct 23, 2026, 3:52\sPM$/);
  assert.equal(f.date(at), "Oct 23, 2026");
  assert.equal(f.date(Date.parse("2026-10-23"), true), "Oct 23, 2026");
  assert.equal(f.monthDay(at), "Oct 23");
  assert.match(f.time(at), /^3:52:07\sPM$/);
  assert.match(f.clock(at), /^03:52:07\sPM$/);
  assert.match(f.wallClock("2026-10-23T03:00:00"), /^03:00\sAM$/);
  assert.match(f.wallClock("2026-10-23T03:00:00", true), /^Fri 03:00\sAM$/);
  assert.match(f.bucketTime(at, 3_600_000), /^Oct 23, 03:52\sPM$/);
  assert.equal(f.bucketTime(at, DAY), "Oct 23, 2026");
  assert.equal(f.bucketTime(at, 7 * DAY), "Oct 23, 2026");
  assert.equal(f.ago(Date.now() - 180_000), "3 minutes ago");
  assert.equal(f.ago(Date.now() - 2 * DAY), "2 days ago");
});

test("a typed size converts to exact bytes", () => {
  f.setLocale("en-US", "en");
  assert.equal(f.typedBytes("2000", 6), 2_000_000_000);
  assert.equal(f.typedBytes(" 1.1 ", 6), 1_100_000);
  assert.equal(f.typedBytes(".5", 6), 500_000);
  assert.equal(f.typedBytes("0.000001", 6), 1);
  assert.equal(f.typedBytes("0", 6), 0);
  // The largest budget the server takes, 2^53 - 1 bytes, and one byte more.
  assert.equal(f.typedBytes("9007199254.740991", 6), Number.MAX_SAFE_INTEGER);
  assert.equal(f.typedBytes("9007199254.740992", 6), undefined);
  assert.equal(f.typedBytes("9007199255", 6), undefined);
  // Finer than a byte, a sign, an exponent, grouping or nothing at all.
  for (const text of ["0.0000001", "-1", "1e3", "1,000", "", ".", "MB"]) assert.equal(f.typedBytes(text, 6), undefined, text);
  f.setLocale("de-DE", "de-DE");
  assert.equal(f.typedBytes("1,5", 6), 1_500_000);
  assert.equal(f.typedBytes("1.5", 6), 1_500_000);
  f.setLocale("en-US", "en");
});

test("typed numbers accept what the page shows", () => {
  f.setLocale("en-US", "en");
  assert.equal(f.typedNumber("1.5"), 1.5);
  assert.ok(Number.isNaN(f.typedNumber("large")));
  assert.ok(f.typedCount("1234", 1234));
  assert.ok(f.typedCount(" 1,234 ", 1234));
  assert.ok(!f.typedCount("1235", 1234));
  assert.ok(!f.typedCount("", 0));
  // A separator in the wrong place is a different number, not the count with grouping.
  assert.ok(!f.typedCount("1.2", 12));
  assert.ok(!f.typedCount("12,34", 1234));
  f.setLocale("de-DE", "de-DE");
  assert.equal(f.typedNumber("1,5"), 1.5);
  assert.equal(f.typedNumber("1.5"), 1.5);
  assert.ok(f.typedCount(f.num(1234), 1234));
  assert.ok(!f.typedCount("1,234", 1234));
  // Locales with their own digits: the count as the dialog shows it is accepted.
  f.setLocale("ar-EG", "en");
  assert.ok(f.typedCount(f.num(1234), 1234));
  assert.ok(f.typedCount("1234", 1234));
  // Locales that group with a no-break space: the space bar types a plain space.
  for (const locale of ["fr-FR", "ru-RU", "sv-SE"]) {
    f.setLocale(locale, "en");
    assert.ok(f.typedCount("1 234", 1234), locale);
    assert.ok(f.typedCount(f.num(1234), 1234), locale);
    assert.ok(!f.typedCount("12 34", 1234), locale);
  }
});

test("the locale is one decision", () => {
  f.setLocale("de-DE", "de-DE");
  assert.equal(f.num(1234567), "1.234.567");
  assert.equal(f.fixed(1234.5, 1), "1234,5");
  assert.equal(f.fixed(23.976, 3, true), "23,976");
  assert.equal(f.bytes(1.4e12), "1,4 TB");
  assert.equal(f.seconds(350), "0,3 s");
  assert.equal(f.pct(12.34, 1), "12,3%");
  assert.equal(f.day(at), "23.10.2026, 15:52");
  assert.equal(f.ago(Date.now() - 180_000), "vor 3 Minuten");
  // English text in a German browser: counts and dates follow the browser, sizes keep the decimal point.
  f.setLocale("de-DE", "en");
  assert.equal(f.num(1234567), "1.234.567");
  assert.equal(f.bytes(1.4e12), "1.4 TB");
  // A tag `Intl` rejects changes nothing: the previous locale stays whole.
  f.setLocale("en-US", "en");
  assert.throws(() => f.setLocale("de-DE", "not a tag"), RangeError);
  assert.equal(f.num(1234567), "1,234,567");
  assert.equal(f.date(at), "Oct 23, 2026");
});
