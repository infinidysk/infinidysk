import { expect, test } from "./fixtures";
import { msg } from "./messages";
import { overflow } from "./routes";

test("read-ahead keeps the low point and reaches the last second of a long trace", async ({ signedIn: page }) => {
  const header = {
    read: { path: "/test", size: 1, served: 1, delivery: "fuse" },
    providers: [],
    summary: { stalls: 0, served: 1, attempts: 1, hedges: 0, hedges_won: 0, seeks: 0 },
  };
  const samples = Array.from({ length: 600 }, (_, i) => ({
    type: "sample", at_ns: (i < 300 ? i : i + 300) * 1e9, ready: i === 598 ? 0 : 4, in_flight: i === 599 ? 7 : 1,
    window: 12, idle_connections: 1, connections: 8, permits_free: 2, budget_free: 0,
  }));
  await page.route("**/api/v1/traces/1", (route) =>
    route.fulfill({ body: [header, ...samples].map((row) => JSON.stringify(row)).join("\n") }),
  );
  await page.goto("/system/traces/1");
  const slider = page.getByRole("slider", { name: msg("traces.samples.title") });
  await expect(slider).toHaveAttribute("aria-valuenow", "598");
  // The plot is decorative. The slider exposes the exact values, but cannot prove that the gap stayed blank.
  const plot = page.getByTestId("sample-plot");
  expect(await plot.evaluate((el) => {
    const bars = Array.from(el.children);
    const last = bars.at(-1)!;
    return {
      overflow: el.scrollWidth - el.clientWidth,
      gap: bars[Math.floor(bars.length / 2)]!.childElementCount === 0,
      peakAtEnd: last.firstElementChild?.getBoundingClientRect().height === last.getBoundingClientRect().height,
    };
  })).toEqual({ overflow: 0, gap: true, peakAtEnd: true });
  const detail = (at: string, ready: number, in_flight: number) =>
    msg("traces.samples.bar", { at, ready, in_flight, window: 12, idle: 1, connections: 8, permits: 2, budget: "0 B" });
  const next = page.getByRole("button", { name: msg("traces.samples.next") });
  await next.press("Enter");
  await expect(next).toBeDisabled();
  await expect(next).toBeFocused();
  await expect(slider).toHaveAttribute("aria-valuetext", detail("899.0 s", 4, 7));
  await slider.press("ArrowLeft");
  await expect(slider).toHaveAttribute("aria-valuetext", detail("898.0 s", 0, 1));
  expect(await overflow(page)).toBe(0);

  // Regular polls drift slightly. They must not draw holes in a continuous read.
  const continuous = samples.slice(0, 90).map((sample, i) => ({ ...sample, at_ns: i * 1.05e9 }));
  await page.route("**/api/v1/traces/2", (route) =>
    route.fulfill({ body: [header, ...continuous].map((row) => JSON.stringify(row)).join("\n") }),
  );
  await page.goto("/system/traces/2");
  expect(await plot.evaluate((el) => Array.from(el.children).every((bar) => bar.childElementCount > 0))).toBe(true);
});

test("read-ahead marks a sampling gap that shares its interval with samples", async ({ signedIn: page }) => {
  const header = {
    read: { path: "/test", size: 1, served: 1, delivery: "fuse" },
    providers: [],
    summary: { stalls: 0, served: 1, attempts: 1, hedges: 0, hedges_won: 0, seeks: 0 },
  };
  const at = (seconds: number) => ({
    type: "sample", at_ns: seconds * 1e9, ready: 4, in_flight: 1,
    window: 12, idle_connections: 1, connections: 8, permits_free: 2, budget_free: 0,
  });
  const seconds = (count: number) => Array.from({ length: count }, (_, i) => i);
  const traces = [
    // A gap shorter than one interval, one across two intervals, and one that leaves intervals blank.
    { at: seconds(3000).filter((s) => s <= 1510 || s >= 1521), marks: [48], blank: 0, count: 1, longest: "11.0 s", after: "1510.0 s" },
    { at: seconds(600).filter((s) => s <= 299 || s >= 304), marks: [47, 48], blank: 0, count: 1, longest: "5000 ms", after: "299.0 s" },
    {
      at: seconds(960).filter((s) => (s <= 105 || s >= 109) && (s <= 304 || s >= 326)),
      marks: [10, 30, 31, 32], blank: 1, count: 2, longest: "22.0 s", after: "304.0 s",
    },
    // Sampling resumes exactly where the third interval starts, so that interval has no gap.
    { at: [0, 1, 4, 5], marks: [0, 1], blank: 1, count: 1, longest: "3000 ms", after: "1000 ms" },
    // Up to a second late is an ordinary poll.
    { at: seconds(1000).map((s) => s * 2), marks: [], blank: 0, count: 0, longest: "", after: "" },
  ];
  for (const [i, trace] of traces.entries()) {
    await page.route(`**/api/v1/traces/${i}`, (route) =>
      route.fulfill({ body: [header, ...trace.at.map(at)].map((row) => JSON.stringify(row)).join("\n") }),
    );
    await page.goto(`/system/traces/${i}`);
    // Both rows are decorative; the caption gives the number of gaps and the longest one in text.
    const plot = page.getByTestId("sample-plot");
    await expect(plot).toBeVisible();
    expect(await plot.evaluate((el) => Array.from(el.children).filter((bar) => bar.childElementCount === 0).length)).toBe(trace.blank);
    const lane = page.getByTestId("sample-gaps");
    if (trace.count === 0) {
      await expect(lane).toHaveCount(0);
      continue;
    }
    expect(await lane.evaluate((el) => Array.from(el.children).flatMap((mark, n) => (mark.firstElementChild?.getBoundingClientRect().height ? [n] : [])))).toEqual(trace.marks);
    await expect(page.getByText(msg("traces.samples.gaps", { count: trace.count, longest: trace.longest, at: trace.after }))).toBeVisible();
    expect(await overflow(page)).toBe(0);
  }
});

test("a torrent file lists its requests and splits its waiting time", async ({ signedIn: page }) => {
  const header = {
    read: { path: "/test", size: 9_000_000, served: 9_000_000, delivery: "fuse" },
    providers: ["Usenet provider"],
    summary: {
      stalls: 1, stall_ns: 4e9, longest_stall_ns: 4e9, first_byte_ns: 4e9, served: 0, attempts: 2, failed: 1, hedges: 0, hedges_won: 0, seeks: 3,
      requests: 1, dropped: 9,
      causes: { budget: 0, permit: 0, connection: 0, pipeline: 0, latency: 1e9, transfer: 5e8, decode: 0, disk: 0, shared: 0, link: 2e9, other: 5e8 },
    },
  };
  const hosted = (at: number, step: string, more: object = {}) => ({ at_ns: at * 1e9, type: "hosted", step, request: 1, ...more });
  const range = { start: 0, end: 9_000_000 };
  const events = [
    hosted(0, "waiting", { offset: 0 }),
    hosted(0.25, "sent", range),
    hosted(0.5, "ended", { how: { failed: "link_refused" } }),
    hosted(0.75, "link_asked"),
    hosted(2.75, "link_given", { renewed: true }),
    hosted(2.75, "sent", range),
    hosted(3, "sent", range),
    hosted(3.5, "answered"),
    hosted(4, "waited", { ns: 4e9 }),
    // Two short waits 40 ms apart are one, and the next is a second away.
    hosted(4.5, "waited", { ns: 1e7 }),
    hosted(4.55, "waited", { ns: 1e7 }),
    hosted(5, "ended", { how: "complete" }),
    // Nobody knows how long this one took, or what a read after the gap waited for.
    hosted(5.2, "sent", { ...range, request: 2 }),
    { at_ns: 5.5e9, type: "dropped", events: 9 },
    hosted(5.8, "waited", { ns: 2e8 }),
    hosted(6, "link_refused", { request: 3, reason: "quota" }),
  ];
  await page.route("**/api/v1/traces/1", (route) =>
    route.fulfill({ body: [header, ...events].map((row) => JSON.stringify(row)).join("\n") }),
  );
  await page.goto("/system/traces/1");
  const split = { total: "4000 ms", link: "2000 ms", latency: "1000 ms", transfer: "500 ms", other: "500 ms" };
  await expect(page.getByText(msg("traces.hosted.split", split))).toBeVisible();
  await expect(page.getByRole("heading", { name: msg("traces.hosted.title") })).toBeVisible();
  await expect(page.getByText(msg("traces.stat.served"), { exact: true })).toHaveCount(0);

  const first = page.getByRole("listitem").filter({ has: page.getByRole("button", { name: msg("traces.hosted.row", { request: 1 }) }) });
  await first.getByRole("button").click();
  for (const text of [
    msg("traces.waterfall.phase.link_renewed", { time: "2000 ms" }),
    msg("traces.waterfall.phase.transfer", { time: "1500 ms" }),
    msg("traces.waterfall.stalled", { time: "4000 ms" }),
    msg("traces.waterfall.stalled", { time: "20 ms" }),
    "failed (link_refused)",
    msg("traces.outcome.retrieved"),
  ]) {
    await expect(first.getByText(text, { exact: true })).toBeVisible();
  }
  await expect(first.getByText(msg("traces.outcome.unfinished"))).toHaveCount(0);
  const row = (request: number) =>
    page.getByRole("listitem").filter({ has: page.getByRole("button", { name: msg("traces.hosted.row", { request }) }) });
  await row(2).getByRole("button").click();
  await expect(row(2)).toContainText(msg("traces.waterfall.phase.latency", { time: "0.0 ms" }));
  await expect(row(2)).toContainText(msg("traces.outcome.unfinished"));
  await expect(row(2)).not.toContainText("stalled");
  await row(3).getByRole("button").click();
  await expect(row(3)).toContainText("failed (quota)");
  // Nothing on the page speaks of Usenet.
  await expect(page.getByText(msg("traces.hosted.seeks"), { exact: true })).toBeVisible();
  for (const word of ["Usenet provider", /segment/i, /hedge/i]) await expect(page.getByRole("main").getByText(word)).toHaveCount(0);
  await page.getByRole("button", { name: msg("traces.stat.reader_about") }).click();
  await expect(page.getByText(msg("traces.hosted.reader_hint")).first()).toBeVisible();
  expect(await overflow(page)).toBe(0);
});

test("a request that a jump left behind keeps its own times", async ({ signedIn: page }) => {
  const header = {
    read: { path: "/test", size: 9_000_000, served: 9_000_000, delivery: "fuse" },
    providers: [],
    summary: {
      stalls: 2, stall_ns: 3e9, longest_stall_ns: 2e9, served: 0, attempts: 2, failed: 0, hedges: 0, hedges_won: 0, seeks: 2, requests: 1, dropped: 0,
      causes: { budget: 0, permit: 0, connection: 0, pipeline: 0, latency: 2e9, transfer: 1e9, decode: 0, disk: 0, shared: 0, link: 0, other: 0 },
    },
  };
  const hosted = (at: number, step: string, more: object = {}) => ({ at_ns: at * 1e9, type: "hosted", step, ...more });
  const events = [
    hosted(0, "sent", { request: 1, start: 0, end: 5_000_000 }),
    hosted(1, "answered", { request: 1 }),
    // The reader jumps to the end of the file and comes back.
    hosted(2, "waiting", { offset: 8_000_000 }),
    hosted(2, "waiting", { offset: 8_000_000, request: 3 }),
    hosted(2, "sent", { request: 3, start: 8_000_000, end: 9_000_000 }),
    // Planned before the jump, and sent only now.
    hosted(3, "sent", { request: 2, start: 5_000_000, end: 8_000_000 }),
    hosted(4, "answered", { request: 3 }),
    hosted(4, "waited", { ns: 2e9 }),
    hosted(6, "waiting", { offset: 3_000_000, request: 1 }),
    hosted(6.5, "ended", { request: 3, how: "complete" }),
    hosted(7, "waited", { ns: 1e9 }),
    hosted(9, "ended", { request: 1, how: "complete" }),
  ];
  await page.route("**/api/v1/traces/1", (route) =>
    route.fulfill({ body: [header, ...events].map((row) => JSON.stringify(row)).join("\n") }),
  );
  await page.goto("/system/traces/1");
  for (const [request, transfer, stalled] of [[1, "8000 ms", "1000 ms"], [3, "2500 ms", "2000 ms"]] as const) {
    const row = page.getByRole("listitem").filter({ has: page.getByRole("button", { name: msg("traces.hosted.row", { request }) }) });
    await row.getByRole("button").click();
    await expect(row.getByText(msg("traces.waterfall.phase.transfer", { time: transfer }), { exact: true })).toBeVisible();
    await expect(row.getByText(msg("traces.waterfall.stalled", { time: stalled }), { exact: true })).toBeVisible();
  }
});
