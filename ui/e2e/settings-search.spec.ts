import type { Locator, Page } from "@playwright/test";
import { categories, settingRows } from "../src/settings-index";
import { api, expect, savedSettings, type Schemas, test } from "./fixtures";
import { msg } from "./messages";

const DESKTOP_ONLY = "does not depend on the width of the page";

const searchButton = (page: Page) => page.getByRole("button", { name: msg("settings.search.button") });
const searchDialog = (page: Page) => page.getByRole("dialog", { name: msg("settings.search.button") });
const searchInput = (page: Page) => searchDialog(page).getByRole("combobox");
const results = (page: Page) => searchDialog(page).getByRole("option");
const heading = (page: Page, title: string) => page.getByRole("heading", { level: 2, name: msg(title), exact: true });

async function find(page: Page, typed: string): Promise<void> {
  await searchButton(page).click();
  await searchInput(page).fill(typed);
}

/** The keys the button names: they differ between a Mac and the rest. */
async function pressShortcut(page: Page): Promise<void> {
  await page.keyboard.press((await searchButton(page).getAttribute("aria-keyshortcuts"))!);
}

/** The control has the focus, shows it, and is in the window with nothing over its top edge. */
async function expectLanded(control: Locator): Promise<void> {
  await expect(control).toBeFocused();
  expect(await control.evaluate((el) => el.matches(":focus-visible")), "the place is marked").toBe(true);
  await expect(control).toBeInViewport();
  const uncovered = () =>
    control.evaluate((el) => {
      const { left, width, top } = el.getBoundingClientRect();
      const front = document.elementFromPoint(left + width / 2, top + 2);
      return !!front && (el.contains(front) || front.contains(el));
    });
  await expect.poll(uncovered, { message: "nothing covers the place" }).toBe(true);
}

/** Answers every read of the settings with what `change` makes of them. A spec cannot give the server a variable. */
async function changeAnswer(page: Page, change: (view: Schemas["SettingsView"]) => void): Promise<void> {
  await page.route("/api/v1/settings", async (route) => {
    if (route.request().method() !== "GET") return route.fallback();
    const view = (await api(page).get("/api/v1/settings")).json<Schemas["SettingsView"]>();
    change(view);
    return route.fulfill({ json: view });
  });
}

/** Holds the answers to `path` until `release` is called. */
async function hold(page: Page, path: string): Promise<() => void> {
  let release!: () => void;
  const released = new Promise<void>((resolve) => { release = resolve; });
  await page.route(path, async (route) => {
    await released;
    return route.fallback();
  });
  return release;
}

test("a result opens its page and its closed group, and marks the control", async ({ signedIn: page }) => {
  await page.goto("/settings/webdav");
  await find(page, "retention");
  await results(page).filter({ hasText: msg("settings.imports.history") }).click();
  await expect(page).toHaveURL("/settings/imports#queue-history");
  await expectLanded(page.getByRole("combobox", { name: msg("settings.imports.history"), exact: true }));
  await expect(page.getByText(msg("settings.save.unsaved"))).toBeHidden();

  // On the page that is open already, a switch, which a browser does not mark after a click.
  await page.getByRole("button", { name: msg("common.advanced_settings") }).click();
  await find(page, msg("settings.imports.verify_offsets"));
  await results(page).first().click();
  const offsets = page.getByRole("switch", { name: msg("settings.imports.verify_offsets") });
  await expectLanded(offsets);
  await expect(offsets).not.toBeChecked();

  // The same result again.
  await page.getByRole("heading", { level: 1 }).click();
  await find(page, msg("settings.imports.verify_offsets"));
  await results(page).first().click();
  await expectLanded(offsets);
});

test("the keyboard alone finds a setting, and Escape goes back", async ({ signedIn: page }) => {
  await page.goto("/settings/webdav");
  const user = page.getByLabel(msg("settings.webdav.user"), { exact: true });
  await user.focus();
  await pressShortcut(page);
  await expect(searchInput(page)).toBeFocused();
  // A key that is still down when the search closes does not reach the field.
  await page.keyboard.down("Backspace");
  await page.keyboard.press("Escape");
  await expect(user).toBeFocused();
  await page.keyboard.down("Backspace");
  await page.keyboard.up("Backspace");
  await expect(user).toHaveValue("admin");

  await pressShortcut(page);
  // A screen reader hears the result that Enter takes from this attribute alone, so it follows every key.
  const active = () =>
    searchInput(page).evaluate((input) => {
      const selected = document.querySelectorAll('[role="option"][aria-selected="true"]');
      return selected.length === 1 && input.getAttribute("aria-activedescendant") === selected[0]!.id;
    });
  await expect.poll(active).toBe(true);
  for (const letter of "delete") {
    await page.keyboard.press(letter);
    await expect.poll(active, { message: `after "${letter}"` }).toBe(true);
  }
  const allow = results(page).filter({ hasText: msg("settings.webdav.client_delete") });
  await page.keyboard.press("ArrowDown");
  await expect(allow).toHaveAttribute("aria-selected", "false");
  await page.keyboard.press("ArrowUp");
  await expect(allow).toHaveAttribute("aria-selected", "true");
  expect(await active()).toBe(true);
  // A key that is held a little too long repeats on the switch, which must not notice. Another key goes up meanwhile.
  await page.keyboard.down("Shift");
  await page.keyboard.down("Enter");
  await expect(page).toHaveURL("/settings/webdav#dav-client-delete");
  await expect(searchDialog(page)).toHaveCount(0);
  await page.keyboard.up("Shift");
  for (let i = 0; i < 3; i++) await page.keyboard.down("Enter");
  await page.keyboard.up("Enter");
  const deletions = page.getByRole("switch", { name: msg("settings.webdav.client_delete") });
  await expectLanded(deletions);
  await expect(deletions).not.toBeChecked();
});

for (const [device, width, height, seen] of [["phone held sideways", 844, 390, 180], ["tablet", 1024, 768, 416]] as const) {
  test(`the keyboard of a ${device} does not cover the results`, async ({ signedIn: page }) => {
    await page.setViewportSize({ width, height });
    // The browser tells the keyboard only through the visual viewport, which a test has to play.
    await page.addInitScript((height) => {
      Object.defineProperty(window, "visualViewport", { value: Object.assign(new EventTarget(), { height, scale: 1 }) });
    }, height);
    await page.goto("/settings/webdav");
    await searchButton(page).click();
    await page.evaluate((height) => {
      Object.assign(visualViewport!, { height });
      visualViewport!.dispatchEvent(new Event("resize"));
    }, seen);
    const last = results(page).last();
    await last.scrollIntoViewIfNeeded();
    const bottom = async () => {
      const box = (await last.boundingBox())!;
      return box.y + box.height;
    };
    await expect.poll(bottom).toBeLessThanOrEqual(seen);
    await expect(searchInput(page)).toBeInViewport({ ratio: 1 });
  });
}

test("a page that loads late takes the focus to the control, but not from a user who went on", async ({ signedIn: page }) => {
  const title = heading(page, "settings.category.performance.title");
  const slider = page.getByRole("slider", { name: msg("performance.advanced.fuse_background") });
  // One key moves the focus on, the other only scrolls.
  for (const key of [null, "Shift+Tab", "PageDown"]) {
    const release = await hold(page, "/api/v1/performance*");
    await page.goto("/settings/webdav");
    await find(page, msg("performance.advanced.fuse_background"));
    if (!key) await page.keyboard.down("ArrowUp");
    await results(page).first().click();
    // The page has its title already, so the focus waits there.
    await expect(title).toBeFocused();
    if (key) await page.keyboard.press(key);
    const before = await page.evaluateHandle(() => document.activeElement);
    release();
    if (key) {
      await expect(slider).toBeVisible();
      expect(await before.evaluate((el) => el === document.activeElement), `the focus after ${key}`).toBe(true);
    } else {
      await expectLanded(slider);
      // An arrow that is still down from the list does not move the slider. Pressed anew, it does.
      await page.keyboard.down("ArrowUp");
      await expect(slider).toHaveAttribute("aria-valuetext", "256");
      await page.keyboard.up("ArrowUp");
      await page.keyboard.press("ArrowUp");
      await expect(slider).not.toHaveAttribute("aria-valuetext", "256");
      await page.getByRole("button", { name: msg("settings.save.discard") }).click();
    }
    await page.unroute("/api/v1/performance*");
  }
});

test("what loads late does not push the setting out of sight, until the user goes on", async ({ signedIn: page }) => {
  // The backup job shows above the control.
  const release = await hold(page, "/api/v1/maintenance");
  await page.goto("/settings/backups#backup-keep");
  const keep = page.getByLabel(msg("backups.storage.keep"), { exact: true });
  await expectLanded(keep);
  release();
  await expect(page.getByRole("group", { name: msg("maintenance.jobs.backup_database.title") })).toBeVisible();
  await expectLanded(keep);
  await expect(keep).toBeInViewport({ ratio: 1 });

  // As a drag of the scroll bar does it. The next change of the page leaves the user there.
  const top = await page.evaluate(async () => {
    scrollTo(0, 0);
    document.querySelector("main")!.append(document.createElement("p"));
    await new Promise((drawn) => requestAnimationFrame(() => requestAnimationFrame(drawn)));
    return scrollY;
  });
  expect(top).toBe(0);
});

test("a job lands on its card and does not start", async ({ signedIn: page }) => {
  await page.goto("/settings/webdav");
  await find(page, msg("maintenance.jobs.remove_unlinked.title"));
  await results(page).first().click();
  const card = page.getByRole("group", { name: msg("maintenance.jobs.remove_unlinked.title") });
  await expectLanded(card);
  await expect(card).toHaveAccessibleDescription(msg("maintenance.jobs.remove_unlinked.blurb"));
  // The card is no control, and still gets the focus back.
  await pressShortcut(page);
  await expect(searchInput(page)).toBeFocused();
  await page.keyboard.press("Escape");
  await expectLanded(card);
  const view = (await api(page).get("/api/v1/maintenance")).json<Schemas["MaintenanceView"]>();
  // The server starts jobs by itself while its nightly window is open.
  const started = [view.running, ...view.runs].filter((run) => run && run.trigger !== "window");
  expect(started).toEqual([]);
});

test("an address leads to its setting, also when it is edited by hand", async ({ signedIn: page }) => {
  // The browser goes to the control itself too, and would put it behind the top bar.
  await page.goto("/settings/access#oidc-issuer");
  await expectLanded(page.getByLabel(msg("settings.access.sso.issuer"), { exact: true }));
  await page.goto("/settings/access#oidc-client-id");
  await expectLanded(page.getByLabel(msg("settings.access.sso.client_id"), { exact: true }));
  // Off without SSO, so its label takes the focus.
  await page.goto("/settings/access#local-login");
  const label = page.locator('label[for="local-login"]');
  await expectLanded(label);
  await expect(label).toHaveAccessibleDescription(msg("settings.access.local_login.sso_off"));

  // Back goes to the setting before, and the search does not stay in front of it.
  await pressShortcut(page);
  await expect(searchDialog(page)).toBeVisible();
  await page.goBack();
  await expect(searchDialog(page)).toHaveCount(0);
  await expectLanded(page.getByLabel(msg("settings.access.sso.client_id"), { exact: true }));
});

test.describe("on a wide page", () => {
  test.beforeEach(({}, testInfo) => test.skip(testInfo.project.name !== "desktop", DESKTOP_ONLY));

  /** What the server would have to say for every control to show, and none to be locked. */
  async function showEverything(page: Page): Promise<void> {
    await changeAnswer(page, (view) => {
      const { settings } = view;
      view.locked = [];
      settings.experiments = view.experiments.map((e) => e.name);
      settings.imports.strategy = "strm";
      settings.rclone_rc.enabled = true;
      settings.network.download_limit_mb_per_s = 63;
      settings.performance.memory_cache_enabled = true;
      settings.performance.disk_cache_enabled = true;
      settings.health.auto_repair = true;
      settings.queue.history_retention_days ??= 30;
      // Both sources: an install with debrid alone has its torrent logins above the SABnzbd fields.
      settings.providers = [
        { id: "00000000-0000-4000-8000-000000000002", name: "First", enabled: false, profile: null, backbone: null, quota: null, pipeline_depth: 1, hostname: "127.0.0.1", port: 119, tls: false, username: "reader", password: "********", max_connections: 10, priority: 0 },
      ];
      settings.debrid.accounts = [
        { id: "00000000-0000-4000-8000-000000000001", name: "TorBox", service: "torbox", token: "********", enabled: true },
      ];
    });
    await page.route("/api/v1/maintenance", async (route) => {
      const view = (await api(page).get("/api/v1/maintenance")).json<Schemas["MaintenanceView"]>();
      const [job] = view.jobs;
      if (!view.jobs.some((j) => j.job === "fetch-recovery-data"))
        view.jobs.push({ ...job!, job: "fetch-recovery-data", always_scheduled: false, has_dry_run: true });
      return route.fulfill({ json: view });
    });
  }

  // Copied, never edited: the row of their category finds them.
  const WITHOUT_A_ROW = ["sab-host", "sab-port", "sab-url-base", "qbit-host", "qbit-port", "qbit-url-base", "dav-address"];

  test("every row of the index leads to its control, and every control has a row", async ({ signedIn: page }) => {
    test.setTimeout(120_000);
    await showEverything(page);
    const wrong: string[] = [];
    for (const { slug } of categories) {
      const rows = settingRows.filter((row) => row.category === slug);
      await page.goto(`/settings/${slug}`);
      await expect(page.getByRole("heading", { level: 2 }).first()).toBeVisible();
      for (const { id, label, panel, under } of rows) {
        // As an edit of the address does it. A change of `location.hash` leaves the focus alone.
        await page.goto(`/settings/${slug}#${id}`);
        const at = () =>
          page.evaluate((id) => {
            const active = document.activeElement as HTMLElement;
            const own = active.id === id || !!active.closest(`#${id}[data-slot="slider"]`);
            const off = document.getElementById(id)?.matches(":disabled, [data-disabled]");
            return own || (!!off && active instanceof HTMLLabelElement && active.htmlFor === id);
          }, id);
        await expect.poll(at, { message: `${slug}#${id} takes the focus` }).toBe(true);
        // The browser follows the changed address too, and must not take the focus away again.
        await page.evaluate(() => new Promise((drawn) => requestAnimationFrame(() => requestAnimationFrame(drawn))));
        await expect.poll(at, { message: `${slug}#${id} keeps the focus` }).toBe(true);
        const focused = page.locator(":focus");
        // A label that takes the focus for its control is plain text. Everything else has a name.
        if (await focused.evaluate((el) => el instanceof HTMLLabelElement)) await expect(focused).toContainText(msg(label));
        else await expect(focused, `${slug}#${id}`).toHaveAccessibleName(new RegExp(msg(label).replace(/[^\p{L}\p{N} ]/gu, ".")));
        // The nearest panel, card or closed group around it, by the name its title gives it.
        const titles = await focused.evaluate((el) => {
          const names: string[] = [];
          for (let up = el.parentElement; up; up = up.parentElement) {
            const by = up.getAttribute("aria-labelledby");
            if (by) names.push(document.getElementById(by)?.textContent ?? "");
            if (up.dataset.slot === "collapsible") names.push(up.querySelector("h3")?.textContent ?? "");
          }
          return names;
        });
        const shownBy = rows.find((row) => row.id === under)?.label;
        if (panel && panel !== shownBy && !titles.some((title) => title.startsWith(msg(panel)))) wrong.push(`${slug}#${id} is not in "${msg(panel)}" but in ${titles.join(", ")}`);
      }

      // The other way round. A control with an ID has a row, wherever it is. The controls of a list have none and
      // belong to the group around them, and so does the switch of a job, which its card stands for.
      const found = await page.locator("main").evaluate(
        (main, known) => {
          const controls = main.querySelectorAll<HTMLElement>('input:not([type="file"], [aria-hidden="true"]), textarea, [role="switch"], [role="slider"], [role="checkbox"], [role="radio"], section [role="combobox"], [role="group"]');
          return [...controls]
            .filter((control) => {
              const own = control.id.replace(/^job-/, "card-").replace(/-custom$/, "");
              if (own && !/^(radix-)?_r_/.test(own)) return !known.includes(own);
              for (let up: HTMLElement | null = control; up; up = up.parentElement) if (known.includes(up.id)) return false;
              return true;
            })
            .map((control) => control.id || control.getAttribute("aria-label") || control.outerHTML.slice(0, 200));
        },
        [...rows.map((row) => row.id), ...WITHOUT_A_ROW],
      );
      const experiments = slug === "experiments" ? /^experiment-/ : /^$/;
      wrong.push(...found.filter((id) => !experiments.test(id)).map((id) => `${slug}: ${id} has no row in src/settings-index.ts`));

      // Equal results are sorted by the order of the index, so it follows the page.
      const inOrder = await page.evaluate(
        (ids) => ids.filter((id, i) => i > 0 && !(document.getElementById(ids[i - 1]!)!.compareDocumentPosition(document.getElementById(id)!) & Node.DOCUMENT_POSITION_FOLLOWING)),
        rows.map((row) => row.id),
      );
      wrong.push(...inOrder.map((id) => `${slug}#${id} comes earlier on the page than in the index`));
    }
    expect(wrong).toEqual([]);
  });

  test("an emptied search lists everything in the order of the pages, from the first", async ({ signedIn: page }) => {
    await page.goto("/settings/webdav");
    await searchButton(page).click();
    const first = await results(page).allTextContents();
    expect(first.length).toBeGreaterThan(80);
    await searchInput(page).fill("zz-no-such-setting");
    await expect(searchDialog(page).getByRole("status")).toHaveText(msg("settings.search.none") + msg("settings.search.elsewhere"));
    // The first result is in sight again when the list was scrolled and it stays the same.
    await searchInput(page).fill("p");
    await results(page).last().scrollIntoViewIfNeeded();
    await searchInput(page).fill("pro");
    await expect(results(page).first()).toBeInViewport({ ratio: 1 });
    await searchInput(page).fill("cache");
    await expect(searchDialog(page).getByRole("status")).toHaveText(msg("settings.search.results", { count: await results(page).count() }));
    await searchInput(page).fill("");
    expect(await results(page).allTextContents()).toEqual(first);
    await expect(results(page).first()).toHaveAttribute("aria-selected", "true");
  });

  test("unsaved edits stay on the same page and ask before another one", async ({ signedIn: page }) => {
    await page.goto("/settings/webdav");
    const user = page.getByLabel(msg("settings.webdav.user"), { exact: true });
    await user.fill("someone-else");
    await find(page, msg("settings.webdav.client_delete"));
    await results(page).first().click();
    await expectLanded(page.getByRole("switch", { name: msg("settings.webdav.client_delete") }));
    await expect(user).toHaveValue("someone-else");

    const question = page.getByRole("alertdialog", { name: msg("common.discard.title") });
    await find(page, msg("settings.imports.history"));
    await results(page).first().click();
    await question.getByRole("button", { name: msg("common.discard.keep") }).click();
    await expect(searchButton(page)).toBeFocused();
    await expect(user).toHaveValue("someone-else");

    await find(page, msg("settings.imports.verify_offsets"));
    await results(page).first().click();
    await question.getByRole("button", { name: msg("common.discard.confirm") }).focus();
    // Held a little too long here too.
    const offsets = page.getByRole("switch", { name: msg("settings.imports.verify_offsets") });
    await page.keyboard.down("Enter");
    await expectLanded(offsets);
    for (let i = 0; i < 3; i++) await page.keyboard.down("Enter");
    await page.keyboard.up("Enter");
    await expect(offsets).not.toBeChecked();
    expect((await savedSettings(page)).webdav.user).toBe("admin");
  });

  test("Discard goes on to a page that loads late", async ({ signedIn: page }) => {
    const release = await hold(page, "/api/v1/maintenance");
    await page.goto("/settings/webdav");
    await page.getByLabel(msg("settings.webdav.user"), { exact: true }).fill("someone-else");
    await find(page, msg("maintenance.jobs.remove_dead_links.title"));
    await results(page).first().click();
    await page.getByRole("alertdialog").getByRole("button", { name: msg("common.discard.confirm") }).click();
    await expect(heading(page, "settings.category.maintenance.title")).toBeFocused();
    release();
    await expectLanded(page.getByRole("group", { name: msg("maintenance.jobs.remove_dead_links.title") }));
  });

  test("Discard after a click in the navigation leaves the focus to the page", async ({ signedIn: page }) => {
    await page.goto("/settings/webdav#dav-user");
    const user = page.getByLabel(msg("settings.webdav.user"), { exact: true });
    await expect(user).toBeFocused();
    await user.fill("someone-else");
    const imports = page.getByRole("navigation", { name: msg("settings.title") }).getByRole("link", { name: msg("settings.category.imports.title") });
    await imports.click();
    await page.getByRole("alertdialog").getByRole("button", { name: msg("common.discard.confirm") }).click();
    await expect(heading(page, "settings.category.imports.title")).toBeVisible();
    await expect(page.locator(":focus-visible")).toHaveCount(0);
  });

  test("a category goes to its title, also by Back while the search is open", async ({ signedIn: page }) => {
    await page.goto("/settings/webdav");
    await find(page, msg("settings.category.access.title"));
    await results(page).first().click();
    await expect(page).toHaveURL("/settings/access");
    const title = heading(page, "settings.category.access.title");
    await expectLanded(title);

    await find(page, msg("settings.access.prometheus"));
    await results(page).first().click();
    await expectLanded(page.getByRole("switch", { name: msg("settings.access.prometheus") }));
    await pressShortcut(page);
    await expect(searchInput(page)).toBeFocused();
    await page.goBack();
    await expect(page).toHaveURL("/settings/access");
    await expectLanded(title);
  });

  test("a setting without its control here goes to the title, which the page explains", async ({ signedIn: page }) => {
    // The server says so on PostgreSQL. This is its text, so it is not in the catalog.
    const reason = "backups are not available on this database";
    let release!: () => void;
    const released = new Promise<void>((resolve) => { release = resolve; });
    await page.route("/api/v1/backups", async (route) => {
      const view = (await api(page).get("/api/v1/backups")).json<Schemas["BackupsView"]>();
      await released;
      return route.fulfill({ json: { ...view, unavailable_reason: reason } });
    });
    await page.goto("/settings/webdav");
    await find(page, msg("backups.storage.keep"));
    await results(page).first().click();
    const title = heading(page, "settings.category.backups.title");
    await expect(title).toBeFocused();
    // Nothing shows as available before the server has answered.
    expect(await page.getByRole("button", { name: msg("backups.upload.button") }).count()).toBe(0);
    expect(await page.getByRole("spinbutton", { name: msg("backups.storage.keep") }).count()).toBe(0);
    release();
    await expect(page.getByText(reason)).toBeVisible();
    await expect(title).toBeFocused();
  });

  test("a hidden, locked or replaced control goes to what stands for it", async ({ signedIn: page }) => {
    await changeAnswer(page, (view) => {
      view.locked = ["queue.nzb_retention_days"];
      view.settings.queue.history_retention_days = null;
    });
    await page.goto("/settings/webdav");
    const choose = async (typed: string) => {
      await find(page, typed);
      await results(page).first().click();
    };

    await choose(msg("settings.webdav.rc_url"));
    const notify = page.getByRole("switch", { name: msg("settings.webdav.rclone_notify") });
    await expectLanded(notify);
    await expect(notify).not.toBeChecked();

    await choose(msg("settings.imports.retention"));
    const label = page.locator("label").filter({ hasText: msg("settings.imports.retention") });
    await expectLanded(label);
    await expect(label).toContainText(msg("common.set_by_environment"));
    // Only the link borrowed the focus. A click ends that.
    await page.getByRole("heading", { level: 1 }).click();
    await expect(label).not.toHaveAttribute("tabindex");

    await choose(msg("settings.imports.history"));
    await expectLanded(page.getByRole("combobox", { name: msg("settings.imports.history"), exact: true }));

    await choose(msg("settings.par2_bucket.endpoint"));
    await expect(page).toHaveURL("/settings/experiments#experiment-par2-bucket");
    // The server supplies the experiment title.
    const experiment = page.getByRole("switch", { name: "Keep PAR2 repairs in S3-compatible storage" });
    await expectLanded(experiment);
    await expect(experiment).not.toBeChecked();
  });

  test("a translated page finds a setting by an English word", async ({ signedIn: page }) => {
    await page.addInitScript(() => localStorage.setItem("language", "de"));
    await page.goto("/settings/webdav");
    await expect(page.locator("html")).toHaveAttribute("lang", "de");
    // The keys find the search whatever its language. "combined" is in the English hint of the limit, which German has.
    const button = page.locator("[aria-keyshortcuts]");
    await button.click();
    await page.getByRole("dialog").getByRole("combobox").fill("combined");
    await page.getByRole("option").first().click();
    await expect(page).toHaveURL("/settings/performance#download-limit");
    await expect(page.getByRole("switch").and(page.locator(":focus"))).toHaveId("download-limit");
  });

  test("the shortcut waits while a sheet or a list is open", async ({ signedIn: page }) => {
    await page.goto("/settings/arr");
    await page.getByRole("button", { name: msg("arr.add") }).first().click();
    const sheet = page.getByRole("dialog", { name: msg("arr.sheet.title_add") });
    await expect(sheet).toBeVisible();
    // The page behind the sheet is hidden from roles.
    const keys = await page.getByRole("button", { name: msg("settings.search.button"), includeHidden: true }).getAttribute("aria-keyshortcuts");
    await page.keyboard.press(keys!);
    await expect(searchDialog(page)).toHaveCount(0);
    await expect(sheet).toBeVisible();

    await page.goto("/settings/download-client");
    await page.getByRole("combobox", { name: msg("settings.sab.default_category") }).click();
    await expect(page.getByRole("listbox")).toBeVisible();
    await page.keyboard.press(keys!);
    await expect(page.getByRole("listbox")).toBeVisible();
    await expect(searchDialog(page)).toHaveCount(0);
  });
});
