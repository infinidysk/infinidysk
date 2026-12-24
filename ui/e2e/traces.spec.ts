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
    type: "sample", at_ns: i * 1e9, ready: i === 598 ? 0 : 4, in_flight: i === 599 ? 7 : 1,
    window: 12, idle_connections: 1, connections: 8, permits_free: 2, budget_free: 0,
  }));
  await page.route("**/api/v1/traces/1", (route) =>
    route.fulfill({ body: [header, ...samples].map((row) => JSON.stringify(row)).join("\n") }),
  );
  await page.goto("/system/traces/1");
  const slider = page.getByRole("slider", { name: msg("traces.samples.title") });
  await expect(slider).toHaveAttribute("aria-valuenow", "598");
  const detail = (at: string, ready: number, in_flight: number) =>
    msg("traces.samples.bar", { at, ready, in_flight, window: 12, idle: 1, connections: 8, permits: 2, budget: "0 B" });
  await page.getByRole("button", { name: msg("traces.samples.next") }).click();
  await expect(slider).toHaveAttribute("aria-valuenow", "599");
  await expect(slider).toHaveAttribute("aria-valuetext", detail("599.0 s", 4, 7));
  await slider.press("ArrowLeft");
  await expect(slider).toHaveAttribute("aria-valuetext", detail("598.0 s", 0, 1));
  expect(await overflow(page)).toBe(0);
});
