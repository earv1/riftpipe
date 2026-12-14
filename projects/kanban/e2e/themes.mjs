// Theme switcher e2e: a device with no (or an unknown) stored choice opens in Night & Brass under a
// light or dark OS, the topbar select changes it, it is saved per device (localStorage, survives a
// reload, not shared with a fresh context), it reaches the card modal too, and an explicit System
// still follows the OS (Classic in light, Graphite & Ice in dark).
import { launchBrowser, openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8171";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;

const step = async (name, fn) => {
  try {
    await fn();
  } catch (err) {
    console.error(`FAIL ${name}: ${err instanceof Error ? err.message : String(err)}`);
    process.exitCode = 1;
    throw err;
  }
};

const browser = await launchBrowser({ headless: true });
try {
  const column = (page, name) =>
    page.locator(".column", { has: page.locator(".column-title", { hasText: name }) });
  const hasTitle = (page, title) =>
    page.waitForFunction(
      (t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t),
      title,
      { timeout: TIMEOUT },
    );
  const addIn = async (page, col, title) => {
    const input = column(page, col).locator(".add-card input");
    await input.fill(title);
    await input.press("Enter");
    await hasTitle(page, title);
  };
  const bodyBg = (page) => page.evaluate(() => getComputedStyle(document.body).backgroundColor);
  const themeAttr = (page) => page.evaluate(() => document.documentElement.dataset.theme);
  const selectValue = (page) => page.evaluate(() => document.querySelector(".theme-select").value);
  const NIGHT_BRASS_BG = "rgb(12, 22, 38)";
  const expectNightBrass = async (page, where) => {
    if ((await themeAttr(page)) !== "night-brass") throw new Error(`${where}: expected data-theme=night-brass, got ${await themeAttr(page)}`);
    if ((await selectValue(page)) !== "night-brass") throw new Error(`${where}: expected the select at night-brass, got ${await selectValue(page)}`);
    const bg = await bodyBg(page);
    if (bg !== NIGHT_BRASS_BG) throw new Error(`${where}: expected Night & Brass bg, got ${bg}`);
  };

  const p = await (await browser.newContext({ viewport: { width: 1280, height: 800 } })).newPage();

  await step("1 a fresh page under a light OS defaults to Night & Brass", async () => {
    await p.goto(base, { waitUntil: "load" });
    await openBoard(p);
    await expectNightBrass(p, "fresh, light OS");
    if (await p.evaluate(() => localStorage.getItem("riftpipe-kanban-theme")) !== null) {
      throw new Error("the default must not be written to localStorage");
    }
  });

  await step("1b a fresh page under a dark OS defaults to Night & Brass too", async () => {
    const d = await (await browser.newContext({ viewport: { width: 1280, height: 800 }, colorScheme: "dark" })).newPage();
    await d.goto(base, { waitUntil: "load" });
    await openBoard(d);
    await expectNightBrass(d, "fresh, dark OS");
    await d.context().close();
  });

  await step("1c an unknown stored theme falls back to Night & Brass", async () => {
    const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
    await ctx.addInitScript(() => localStorage.setItem("riftpipe-kanban-theme", "no-such-theme"));
    const u = await ctx.newPage();
    await u.goto(base, { waitUntil: "load" });
    await openBoard(u);
    await expectNightBrass(u, "unknown stored theme");
    await ctx.close();
  });

  await step("1d before data-theme is set (first paint) the root has the Night & Brass colours", async () => {
    for (const colorScheme of ["light", "dark"]) {
      await p.emulateMedia({ colorScheme });
      const bg = await p.evaluate(() => {
        const root = document.documentElement;
        const saved = root.dataset.theme;
        delete root.dataset.theme;
        const out = getComputedStyle(document.body).backgroundColor;
        root.dataset.theme = saved;
        return out;
      });
      if (bg !== NIGHT_BRASS_BG) throw new Error(`no data-theme under a ${colorScheme} OS: expected Night & Brass bg, got ${bg}`);
    }
    await p.emulateMedia({ colorScheme: "light" });
  });

  await step("2 selecting a theme changes it and it survives a reload", async () => {
    await p.selectOption(".theme-select", "graphite-ice");
    const bg = await bodyBg(p);
    if (bg !== "rgb(22, 25, 27)") throw new Error(`expected Graphite & Ice bg, got ${bg}`);
    await p.reload({ waitUntil: "load" });
    await openBoard(p);
    if ((await themeAttr(p)) !== "graphite-ice") throw new Error(`theme lost on reload, got ${await themeAttr(p)}`);
    if ((await bodyBg(p)) !== "rgb(22, 25, 27)") throw new Error(`bg lost on reload: ${await bodyBg(p)}`);
  });

  await step("3 the card modal uses the saved theme too", async () => {
    await addIn(p, "Todo", "t1");
    await p.locator(".card .title-link", { hasText: "t1" }).click();
    await p.waitForSelector("dialog.card-modal[open]", { timeout: TIMEOUT });
    const dialogBg = await p.evaluate(() => getComputedStyle(document.querySelector("dialog.card-modal")).backgroundColor);
    if (dialogBg !== "rgb(31, 34, 37)") throw new Error(`expected Graphite & Ice card bg, got ${dialogBg}`);
    await p.keyboard.press("Escape");
    await p.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  });

  await step("4 an explicit System follows the OS colour scheme and survives a reload", async () => {
    await p.selectOption(".theme-select", "system");
    await p.emulateMedia({ colorScheme: "dark" });
    const dark = await bodyBg(p);
    if (dark !== "rgb(22, 25, 27)") throw new Error(`expected dark System bg, got ${dark}`);
    await p.emulateMedia({ colorScheme: "light" });
    const light = await bodyBg(p);
    if (light !== "rgb(244, 245, 247)") throw new Error(`expected light System bg, got ${light}`);
    await p.reload({ waitUntil: "load" });
    await openBoard(p);
    if ((await themeAttr(p)) !== "system") throw new Error(`System lost on reload, got ${await themeAttr(p)}`);
    if ((await selectValue(p)) !== "system") throw new Error(`the select lost System on reload, got ${await selectValue(p)}`);
    if ((await bodyBg(p)) !== "rgb(244, 245, 247)") throw new Error(`expected light System bg after reload, got ${await bodyBg(p)}`);
  });

  await step("5 a second, fresh device starts at Night & Brass (not shared)", async () => {
    const q = await (await browser.newContext({ viewport: { width: 1280, height: 800 } })).newPage();
    await q.goto(base, { waitUntil: "load" });
    await openBoard(q);
    await expectNightBrass(q, "a second, fresh device");
  });

  await step("6 at 390×844 the topbar wraps: no sideways scroll, the theme select is on screen", async () => {
    await p.setViewportSize({ width: 390, height: 844 });
    await p.waitForTimeout(200);
    await p.screenshot({ path: "/tmp/rc-themes-390.png" });
    const m = await p.evaluate(() => {
      const r = document.querySelector(".theme-select").getBoundingClientRect();
      return { scrollWidth: document.documentElement.scrollWidth, left: Math.round(r.left), right: Math.round(r.right) };
    });
    if (m.scrollWidth > 390) throw new Error(`the page is ${m.scrollWidth} px wide at 390 (see /tmp/rc-themes-390.png)`);
    if (m.left < 0 || m.right > 390) throw new Error(`the theme select is off screen at 390: ${m.left}..${m.right}`);
  });

  console.log("OK themes");
} finally {
  await browser.close();
}
