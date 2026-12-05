// Theme switcher e2e: default is System (Classic in light, Graphite & Ice in dark), the topbar
// select changes it, it is saved per device (localStorage, survives a reload, not shared with a
// fresh context), and it reaches the card modal too.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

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

const browser = await chromium.launch({ headless: true });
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

  const p = await (await browser.newContext({ viewport: { width: 1280, height: 800 } })).newPage();

  await step("1 a fresh page defaults to System, Classic colours in light mode", async () => {
    await p.goto(base, { waitUntil: "load" });
    await openBoard(p);
    if ((await themeAttr(p)) !== "system") throw new Error(`expected data-theme=system, got ${await themeAttr(p)}`);
    const bg = await bodyBg(p);
    if (bg !== "rgb(244, 245, 247)") throw new Error(`expected Classic bg, got ${bg}`);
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

  await step("4 System follows the OS colour scheme", async () => {
    await p.selectOption(".theme-select", "system");
    await p.emulateMedia({ colorScheme: "dark" });
    const dark = await bodyBg(p);
    if (dark !== "rgb(22, 25, 27)") throw new Error(`expected dark System bg, got ${dark}`);
    await p.emulateMedia({ colorScheme: "light" });
    const light = await bodyBg(p);
    if (light !== "rgb(244, 245, 247)") throw new Error(`expected light System bg, got ${light}`);
  });

  await step("5 a second, fresh device starts at System (not shared)", async () => {
    const q = await (await browser.newContext({ viewport: { width: 1280, height: 800 } })).newPage();
    await q.goto(base, { waitUntil: "load" });
    await openBoard(q);
    if ((await themeAttr(q)) !== "system") throw new Error(`expected a fresh device at system, got ${await themeAttr(q)}`);
  });

  console.log("OK themes");
} finally {
  await browser.close();
}
