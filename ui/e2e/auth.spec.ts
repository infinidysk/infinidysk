import type { Page } from "@playwright/test";
import { duration } from "../src/format";
import { ADMIN, api, expect, openAccountMenu, test } from "./fixtures";
import { msg, msgText } from "./messages";
import { SETTINGS, arrived } from "./routes";

const signIn = (page: Page) => page.getByRole("button", { name: msg("auth.submit.sign_in") });

async function fillSignIn(page: Page, password: string): Promise<void> {
  await page.getByLabel(msg("auth.username")).fill(ADMIN.username);
  await page.getByLabel(msg("auth.password"), { exact: true }).fill(password);
}

/** Whether the server takes this browser's session: the settings are for a signed-in admin only. */
const settingsStatus = async (page: Page) => (await api(page).get("/api/v1/settings")).status;

test("signs in with the admin account and out again", async ({ page }) => {
  await page.goto("/");
  await fillSignIn(page, ADMIN.password);
  await signIn(page).click();
  await expect(page.getByRole("heading", { level: 1, name: msg("overview.title") })).toBeVisible();
  expect(await settingsStatus(page)).toBe(200);

  await openAccountMenu(page);
  await page.getByRole("menuitem", { name: msg("layout.account.sign_out") }).click();
  await expect(signIn(page)).toBeVisible();
  // This browser has no session any more. (Sign-out clears the cookie; that is all it does.)
  expect(await settingsStatus(page)).toBe(401);
});

test("a wrong password is refused and the right one still works", async ({ page }) => {
  await page.goto("/");
  await fillSignIn(page, "placeholder-wrong-password");
  const refused = page.waitForResponse((answer) => new URL(answer.url()).pathname === "/api/v1/auth/login");
  await signIn(page).click();
  expect((await refused).status()).toBe(401);
  await expect(page.getByRole("alert").filter({ hasText: msg("auth.error.wrong") })).toBeVisible();
  expect(await settingsStatus(page)).toBe(401);

  await fillSignIn(page, ADMIN.password);
  await signIn(page).click();
  await expect(page.getByRole("heading", { level: 1, name: msg("overview.title") })).toBeVisible();
  expect(await settingsStatus(page)).toBe(200);
});

test("sign-in keeps a short refusal and counts down a longer lockout before allowing a retry", async ({ page }) => {
  // Only the first two replies are synthetic. The next sign-in must reach the server.
  const now = Date.UTC(2026, 11, 20, 12);
  await page.clock.setFixedTime(now);
  // Both reasons come from the server.
  const busy = "A sign-in from this client is still running";
  let wait = 1;
  await page.route(
    "/api/v1/auth/login",
    (route) => route.fulfill({
      status: 429,
      headers: { "Retry-After": String(wait) },
      json: { error: wait === 1 ? busy : "too many failed sign-ins" },
    }),
    { times: 2 },
  );
  await page.goto("/");
  await fillSignIn(page, ADMIN.password);
  await signIn(page).click();
  const alert = page.getByRole("alert");
  await expect(alert).toHaveText(msgText("auth.error.server", { message: busy }));
  await expect(signIn(page)).toBeEnabled();

  wait = 3;
  await signIn(page).click();
  const countdown = (seconds: number) => msg("auth.throttled.message", { time: duration(seconds) });
  // Only the visible copy ticks. The alert announces the original wait once.
  const ticking = alert.locator('span[aria-hidden="true"]');
  await expect(ticking).toHaveText(countdown(3));
  await expect(ticking).toBeVisible();
  await expect(signIn(page)).toBeDisabled();
  await page.clock.setFixedTime(now + 2000);
  await expect(ticking).toHaveText(countdown(1));
  await expect(alert).toMatchAriaSnapshot(`- alert: ${JSON.stringify(countdown(3))}`);
  await expect(signIn(page)).toBeDisabled();

  await page.clock.setFixedTime(now + 3000);
  await expect(alert).toHaveCount(0);
  await expect(signIn(page)).toBeEnabled();
  await signIn(page).click();
  await expect(page.getByRole("heading", { level: 1, name: msg("overview.title") })).toBeVisible();
  expect(await settingsStatus(page)).toBe(200);
});

test("a page opened without a session shows the sign-in form, then the page asked for", async ({ page }) => {
  const webdav = SETTINGS[1]!;
  await page.goto(webdav.path);
  await expect(signIn(page)).toBeVisible();
  await fillSignIn(page, ADMIN.password);
  await signIn(page).click();
  await arrived(page, webdav);
});
