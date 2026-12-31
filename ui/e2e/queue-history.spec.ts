import type { Page } from "@playwright/test";
import { type Schemas, api, expect, test } from "./fixtures";
import { msg } from "./messages";
import { MAIN } from "./routes";

const HISTORY = "/api/v1/history";

const row = (page: Page, name: string) => page.getByRole("row").filter({ hasText: name });
/** Both layouts hold the status and its button; one shows at each width. */
const showError = (page: Page, name: string) => row(page, name).getByRole("button", { name: msg("queue.error.show") }).filter({ visible: true });
const more = (page: Page, name: string) => row(page, name).getByRole("button", { name: msg("common.more_actions", { name }) });
const action = (page: Page, name: string, label: string) => row(page, name).getByRole("button", { name: label, exact: true });

test("a refused NZB offers no retry or download, says why, and can be removed", async ({ signedIn: page }) => {
  // No event stream: the page itself reads the history again after an upload.
  await page.route((url) => url.pathname === "/api/v1/events", (route) => route.abort());
  await page.goto(MAIN.queue.path);
  // A real refusal: the server cannot read the file, so it records a failure and keeps no NZB.
  const answered = page.waitForResponse((answer) => new URL(answer.url()).pathname === "/api/v1/queue" && answer.request().method() === "POST");
  await page.locator('input[type="file"]').setInputFiles({ name: "refused.nzb", mimeType: "application/x-nzb", buffer: Buffer.from("no NZB") });
  expect((await answered).status()).toBe(400);
  await expect(row(page, "refused")).toBeVisible();
  const [job] = (await api(page).get(HISTORY)).json<Schemas["HistoryJob"][]>();
  expect(job).toMatchObject({ name: "refused", status: "failed", has_nzb: false });

  await expect(action(page, "refused", msg("queue.retry"))).toHaveCount(0);
  await expect(row(page, "refused").getByRole("link", { name: msg("queue.action.download_nzb") })).toHaveCount(0);
  await expect(more(page, "refused")).toHaveCount(0);

  await showError(page, "refused").press("Enter");
  const dialog = page.getByRole("dialog", { name: msg("queue.error.import_failed") });
  // The server writes the failure.
  await expect(dialog.getByText(job!.fail_message!)).toBeVisible();
  await expect(dialog.getByText(msg("queue.error.no_nzb"))).toBeVisible();
  await expect(dialog.getByRole("button", { name: msg("queue.retry") })).toHaveCount(0);
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();

  await action(page, "refused", msg("queue.action.remove")).click();
  await page.getByRole("alertdialog").getByRole("button", { name: msg("queue.action.remove") }).click();
  await expect(row(page, "refused")).toHaveCount(0);
  expect((await api(page).get(HISTORY)).json()).toEqual([]);
});

test("a job that kept its NZB still downloads it, and a failed one retries", async ({ signedIn: page }) => {
  const job = (n: number, change: Partial<Schemas["HistoryJob"]>): Schemas["HistoryJob"] => ({
    id: `00000000-0000-4000-8000-${String(n).padStart(12, "0")}`,
    name: `job-${n}`,
    file_name: `job-${n}.nzb`,
    status: "completed",
    category: "",
    created_at: Date.now() - n * 1000,
    total_bytes: 1_000_000,
    download_seconds: 1,
    has_nzb: true,
    ...change,
  });
  const failed = job(1, { status: "failed", fail_message: "articles are missing" });
  const done = job(2, {});
  const seeded = job(3, { has_nzb: false });
  await page.route((url) => url.pathname === HISTORY, (route) => route.fulfill({ json: [failed, done, seeded] }));
  await page.goto(MAIN.queue.path);

  const download = page.getByRole("menuitem", { name: msg("queue.action.download_nzb") });
  await more(page, failed.name).press("Enter");
  await expect(download).toHaveAttribute("href", `${HISTORY}/${failed.id}/nzb`);
  await page.keyboard.press("Escape");
  // Two actions fit in the row, so a completed job has no menu.
  await expect(row(page, done.name).getByRole("link", { name: msg("queue.action.download_nzb") })).toHaveAttribute("href", `${HISTORY}/${done.id}/nzb`);
  await expect(action(page, done.name, msg("queue.retry"))).toHaveCount(0);
  await expect(row(page, seeded.name).getByRole("link", { name: msg("queue.action.download_nzb") })).toHaveCount(0);
  await expect(action(page, seeded.name, msg("queue.action.remove"))).toBeVisible();

  await showError(page, failed.name).click();
  const dialog = page.getByRole("dialog", { name: msg("queue.error.import_failed") });
  await expect(dialog.getByText(msg("queue.error.no_nzb"))).toHaveCount(0);
  // The job is not on the server any more: the list was older. The server checks again and the page says so.
  const answered = page.waitForResponse((answer) => new URL(answer.url()).pathname === `${HISTORY}/${failed.id}/retry`);
  await dialog.getByRole("button", { name: msg("queue.retry") }).click();
  expect((await answered).status()).toBe(404);
  await expect(page.getByRole("main").getByRole("alert")).toBeVisible();
});
