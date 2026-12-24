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
