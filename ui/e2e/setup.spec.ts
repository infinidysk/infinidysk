import { ADMIN, authStatus, expect, openAccountMenu, test } from "./fixtures";
import { msg } from "./messages";

// A fresh install: no admin account yet.
test.use({ account: false });

// Not the name the server would pick by itself, so the test proves that the form's name is used.
const OWNER = "owner";

test("a fresh install asks for the admin account, then opens the app signed in", async ({ page }) => {
  await page.goto("/");
  const create = page.getByRole("button", { name: msg("auth.submit.setup") });
  await expect(create).toBeVisible();
  await expect(page.getByText(msg("auth.description.setup"))).toBeVisible();

  await page.getByLabel(msg("auth.username")).fill(OWNER);
  await page.getByLabel(msg("auth.password"), { exact: true }).fill(ADMIN.password);
  await page.getByLabel(msg("auth.confirm_password")).fill(ADMIN.password);
  await create.click();

  await expect(page).toHaveURL("/overview");
  await expect(page.getByRole("heading", { level: 1, name: msg("overview.title") })).toBeVisible();
  await openAccountMenu(page, OWNER);
  await expect(page.getByRole("menuitem", { name: msg("layout.account.sign_out") })).toBeVisible();

  // The server agrees: the account exists and this browser holds its session.
  expect(await authStatus(page)).toMatchObject({ setup_required: false, account: true, user: OWNER, method: "password" });
});

test("two different passwords keep the account from being created", async ({ page }) => {
  await page.goto("/");
  await page.getByLabel(msg("auth.username")).fill(OWNER);
  await page.getByLabel(msg("auth.password"), { exact: true }).fill(ADMIN.password);
  await page.getByLabel(msg("auth.confirm_password")).fill(`${ADMIN.password}-typo`);
  await expect(page.getByText(msg("auth.mismatch"))).toBeVisible();
  await expect(page.getByRole("button", { name: msg("auth.submit.setup") })).toBeDisabled();
  expect(await authStatus(page)).toMatchObject({ setup_required: true, account: false });
});
