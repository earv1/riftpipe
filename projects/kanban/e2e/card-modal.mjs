// Card modal e2e: a card opens as a wide centred <dialog> (:modal, focus kept inside), Esc,
// a backdrop click or Back closes it, a drag out of it doesn't, focus returns to the card's
// title, at phone width it takes the full screen, and a save in flight on close stays in its card.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8168";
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
  const modalShows = (page, title) =>
    page.waitForFunction(
      (t) => document.querySelector("dialog.card-modal[open] .detail-title")?.value === t,
      title,
      { timeout: TIMEOUT },
    );
  const modalClosed = (page) => page.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  const rect = (page) =>
    page.evaluate(() => {
      const r = document.querySelector(".drawer").getBoundingClientRect();
      return { left: r.left, top: r.top, width: r.width, height: r.height };
    });
  const openByClick = async (page, title) => {
    await page.locator(".card .title-link", { hasText: title }).click();
    await modalShows(page, title);
  };

  const p = await (await browser.newContext({ viewport: { width: 1280, height: 800 } })).newPage();
  p.on("dialog", (d) => void d.accept());
  const pageErrors = [];
  p.on("pageerror", (e) => pageErrors.push(e.message));

  await step("1 Enter on a focused card title opens a modal <dialog>", async () => {
    await p.goto(base, { waitUntil: "load" });
    await openBoard(p);
    await addIn(p, "Todo", "m1");
    await addIn(p, "Todo", "m2");
    await p.locator(".card .title-link", { hasText: "m1" }).focus();
    await p.keyboard.press("Enter");
    await modalShows(p, "m1");
    const info = await p.evaluate(() => {
      const d = document.querySelector(".drawer");
      return { tag: d.tagName, open: d.open, modal: d.matches(":modal") };
    });
    if (info.tag !== "DIALOG" || !info.open || !info.modal) throw new Error(`expected an open modal DIALOG, got ${JSON.stringify(info)}`);
  });

  await step("2 the modal is wide and centred", async () => {
    const r = await rect(p);
    if (r.width < 1000) throw new Error(`width ${r.width} < 1000`);
    if (Math.abs(r.left + r.width / 2 - 640) > 2) throw new Error(`not centred horizontally: ${JSON.stringify(r)}`);
    if (Math.abs(r.top + r.height / 2 - 400) > 2) throw new Error(`not centred vertically: ${JSON.stringify(r)}`);
  });

  await step("3 focus stays inside the dialog (Tab ×25)", async () => {
    const inside = () => p.evaluate(() => document.activeElement?.closest("dialog.card-modal") !== null);
    if (!(await inside())) throw new Error("focus is not inside the dialog after opening");
    for (let i = 1; i <= 25; i++) {
      await p.keyboard.press("Tab");
      const where = await p.evaluate(() => {
        const a = document.activeElement;
        if (a === document.body) return "body";
        if (a?.closest("dialog.card-modal")) return "dialog";
        return `${a?.tagName}.${a?.className}`;
      });
      if (where !== "dialog" && where !== "body") throw new Error(`Tab ${i} left the dialog: ${where}`);
    }
  });

  await step("4 Esc closes it and focus returns to the card title", async () => {
    await p.keyboard.press("Escape");
    await modalClosed(p);
    if (new URL(p.url()).searchParams.has("card")) throw new Error(`card= still in the URL: ${p.url()}`);
    const active = await p.evaluate(() => {
      const a = document.activeElement;
      return { link: a?.classList.contains("title-link") ?? false, text: a?.textContent?.trim() };
    });
    if (!active.link || active.text !== "m1") throw new Error(`focus should be on m1's title, got ${JSON.stringify(active)}`);
  });

  await step("5 a backdrop click closes it, a drag out of it doesn't, Back does", async () => {
    await openByClick(p, "m1");
    await p.mouse.click(5, 5);
    await modalClosed(p);

    await openByClick(p, "m1");
    const t = await p.locator(".drawer .detail-title").boundingBox();
    if (!t) throw new Error("no .detail-title box");
    await p.mouse.move(t.x + t.width / 2, t.y + t.height / 2);
    await p.mouse.down();
    await p.mouse.move(5, 5);
    await p.mouse.up();
    await p.waitForTimeout(300);
    if (!(await p.locator("dialog.card-modal[open]").count())) throw new Error("a drag that ended on the backdrop closed the modal");

    await p.goBack({ waitUntil: "commit" });
    await modalClosed(p);
  });

  await step("6 at 390×844 the modal takes the full width", async () => {
    const m = await (await browser.newContext({ viewport: { width: 390, height: 844 } })).newPage();
    await m.goto(base, { waitUntil: "load" });
    await openBoard(m);
    await addIn(m, "Todo", "m1");
    await openByClick(m, "m1");
    const r = await rect(m);
    if (r.width < 388 || r.left > 1) throw new Error(`expected full width, got ${JSON.stringify(r)}`);
  });

  await step("7 a description save still in flight on close stays in its own card", async () => {
    const long = "alpha text ".repeat(300).trim();
    await p.evaluate(async (text) => {
      await window.riftpipe.writeFile("tickets/tk_race0001/row.toml", 'column = "Todo"\ndone = false\nposition = 10\n');
      await window.riftpipe.writeFile("tickets/tk_race0001/card.md", `# race-a\n\n${text}\n`);
      await window.riftpipe.writeFile("tickets/tk_race0002/row.toml", 'column = "Todo"\ndone = false\nposition = 11\n');
      await window.riftpipe.writeFile("tickets/tk_race0002/card.md", "# race-b\n");
    }, long);
    await hasTitle(p, "race-b");
    await openByClick(p, "race-a");
    await p.locator(".detail-edit").click();
    await p.locator(".detail-description").waitFor({ timeout: TIMEOUT });
    await p.locator(".detail-edit-done").click();
    await p.keyboard.press("Escape");
    await modalClosed(p);
    await openByClick(p, "race-b");
    await p.waitForTimeout(1500);
    const b = await p.evaluate(() => window.riftpipe.readFile("tickets/tk_race0002/card.md"));
    if (b !== "# race-b\n") throw new Error(`race-b's card.md changed: ${JSON.stringify(b.slice(0, 80))}`);
    if (await p.locator(".detail-description-view").count()) throw new Error("race-b shows a description");
    if (pageErrors.length) throw new Error(`page errors: ${pageErrors.join("; ")}`);
    await p.keyboard.press("Escape");
    await modalClosed(p);
  });

  console.log("OK card-modal");
} finally {
  await browser.close();
}
