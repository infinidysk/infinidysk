import { type AddressInfo, createServer } from "node:net";
import { type Schemas, expect, savedSettings, test as base } from "./fixtures";
import { msg, msgText } from "./messages";
import { SETTINGS, arrived } from "./routes";

// No Usenet provider is involved. The "provider" is a loopback port that closes every
// connection, so the server's own login check fails for a real reason.
const test = base.extend<object, { port: number }>({
  // Taken for the worker's whole life. The server dials a saved provider until it stops,
  // and a port that is free again could by then belong to another test.
  port: [
    async ({}, use) => {
      const listener = createServer((socket) => socket.destroy());
      await new Promise<void>((done) => listener.listen(0, "127.0.0.1", done));
      await use((listener.address() as AddressInfo).port);
      await new Promise((done) => listener.close(done));
    },
    { scope: "worker" },
  ],
});

test("a provider that cannot be reached is refused with the reason, and can still be added", async ({ signedIn: page, port }) => {
  const providers = SETTINGS[0]!;
  await page.goto(providers.path);
  await arrived(page, providers);
  await expect(page.getByText(msg("providers.empty.title"))).toBeVisible();

  // An empty list shows the button twice. This is the one beside the section's heading.
  const heading = page.getByRole("heading", { level: 2, name: msg("settings.category.providers.title"), exact: true });
  await page.locator("header").filter({ has: heading }).getByRole("button", { name: msg("providers.add") }).click();
  const sheet = page.getByRole("dialog");
  await sheet.getByRole("combobox", { name: msg("providers.sheet.profile") }).click();
  await page.getByRole("option", { name: msg("providers.sheet.custom") }).click();
  await sheet.getByLabel(msg("providers.sheet.hostname")).fill("127.0.0.1");
  await sheet.getByLabel(msg("providers.sheet.port")).fill(String(port));
  await sheet.getByRole("switch", { name: msg("providers.sheet.tls") }).click();
  await sheet.getByLabel(msg("providers.sheet.name")).fill("Loopback");
  await sheet.getByLabel(msg("providers.sheet.username"), { exact: true }).fill("reader");
  await sheet.getByLabel(msg("providers.sheet.password"), { exact: true }).fill("placeholder-provider");

  const checked = page.waitForResponse((answer) => new URL(answer.url()).pathname === "/api/v1/providers/check");
  await sheet.getByRole("button", { name: msg("providers.sheet.submit_add") }).click();
  const answer = await checked;
  // 200: the server dialled the port. A provider it refuses without a connection is a 400, also with a reason.
  expect(answer.status()).toBe(200);
  const check = (await answer.json()) as Schemas["ProviderCheck"];
  // The server writes the reason, so the test takes it from the answer and not from the catalog.
  expect(check.error, "the check answers with a reason").toBeTruthy();
  await expect(sheet.getByRole("alert")).toContainText(msgText("providers.sheet.login_failed", { error: check.error }));
  expect((await savedSettings(page)).providers).toHaveLength(0);

  await sheet.getByRole("button", { name: msg("providers.sheet.add_anyway") }).click();
  await expect(sheet).toBeHidden();
  const saved = (await savedSettings(page)).providers;
  expect(saved).toHaveLength(1);
  // The password comes back masked: the server never returns a secret.
  expect(saved[0]).toMatchObject({ name: "Loopback", hostname: "127.0.0.1", port, tls: false, username: "reader", password: "********" });
});
