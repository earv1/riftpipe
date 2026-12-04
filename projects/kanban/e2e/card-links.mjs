// Card links e2e: opening a card puts it in the URL (`card=`), a reload or a fresh tab opens it,
// Back closes it, closing drops it; the All view's form; a missing card just shows the board.
import { chromium } from "playwright";

const PORT = process.env.PORT || "8167";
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
  const ctxA = await browser.newContext();
  const ctxB = await browser.newContext();
  const a = await ctxA.newPage();
  const b = await ctxB.newPage();
  // No error dialog may show anywhere in this test (a missing card included).
  const dialogs = [];
  for (const p of [a, b]) p.on("dialog", (d) => { dialogs.push(`${d.type()}: ${d.message()}`); void d.dismiss(); });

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
  const drawerShows = async (page, title) => {
    await page.waitForFunction(
      (t) => document.querySelector(".drawer .detail-title")?.value === t,
      title,
      { timeout: TIMEOUT },
    );
  };
  const drawerClosed = (page) => page.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  const params = (page) => new URL(page.url()).searchParams;
  const hashOf = (page) => new URL(page.url()).hash;

  let ticket = "";
  let cardLink = "";
  let cardId = "";

  await step("1 open a card: card= joins b= and the ticket", async () => {
    await a.goto(base, { waitUntil: "load" });
    await a.waitForSelector(".first-board input[name=board-name]", { timeout: TIMEOUT });
    await a.locator(".first-board input[name=board-name]").fill("Alpha");
    await a.locator(".first-board button[type=submit]").click();
    await a.waitForSelector(".add-card input", { timeout: TIMEOUT });
    await addIn(a, "Todo", "c1");
    await addIn(a, "Todo", "c2");
    ticket = hashOf(a);
    if (ticket.length < 2) throw new Error(`expected a ticket in the hash, got ${a.url()}`);
    const before = await a.evaluate(() => history.length);

    await a.locator(".card .title-link", { hasText: "c1" }).click();
    await drawerShows(a, "c1");
    await a.waitForURL(/[?&]card=tk_[0-9a-f]+(&|#|$)/, { timeout: TIMEOUT });
    cardId = params(a).get("card");
    if (params(a).get("b") !== "alpha") throw new Error(`expected b=alpha kept, got ${a.url()}`);
    if (hashOf(a) !== ticket) throw new Error(`expected the ticket kept, got ${a.url()}`);
    const after = await a.evaluate(() => history.length);
    if (after !== before + 1) throw new Error(`opening a card should push one entry (${before} → ${after})`);
    cardLink = a.url();
  });

  await step("2 reload opens the card", async () => {
    await a.reload({ waitUntil: "load" });
    await drawerShows(a, "c1");
    if (params(a).get("card") !== cardId) throw new Error(`card param lost on reload: ${a.url()}`);
  });

  await step("3 Back closes the card", async () => {
    await a.goBack({ waitUntil: "commit" });
    await drawerClosed(a);
    if (params(a).has("card")) throw new Error(`card param still there after Back: ${a.url()}`);
    if (params(a).get("b") !== "alpha" || hashOf(a) !== ticket) throw new Error(`board lost after Back: ${a.url()}`);
    await hasTitle(a, "c2");
  });

  await step("4 Forward opens it again", async () => {
    await a.goForward({ waitUntil: "commit" });
    await drawerShows(a, "c1");
  });

  await step("5 closing drops card= without a new entry", async () => {
    const before = await a.evaluate(() => history.length);
    await a.locator(".drawer-close").click();
    await drawerClosed(a);
    await a.waitForFunction(() => !new URLSearchParams(location.search).has("card"), null, { timeout: TIMEOUT });
    const after = await a.evaluate(() => history.length);
    if (after !== before) throw new Error(`closing should replace the entry (${before} → ${after})`);
  });

  await step("6 a fresh browser opens the pasted link (cards sync in after the connect)", async () => {
    await b.goto(cardLink, { waitUntil: "load" });
    await drawerShows(b, "c1");
    if (params(b).get("card") !== cardId) throw new Error(`card param lost: ${b.url()}`);
    await b.locator(".drawer-close").click();
    await drawerClosed(b);
  });

  await step("7 a card the board doesn't have: the board shows, no dialog", async () => {
    await b.goto(`${base}?b=alpha&card=tk_00000000${ticket}`, { waitUntil: "load" });
    await hasTitle(b, "c1");
    await b.waitForTimeout(500);
    if (await b.locator(".drawer").count()) throw new Error("a drawer opened for a missing card");
    // Another board's card (here: not on this browser's list) is dropped from the URL.
    await b.goto(`${base}?b=alpha&card=nope%2Ftk_1${ticket}`, { waitUntil: "load" });
    await hasTitle(b, "c1");
    await b.waitForFunction(() => !new URLSearchParams(location.search).has("card"), null, { timeout: TIMEOUT });
    if (await b.locator(".drawer").count()) throw new Error("a drawer opened for another board's card");
  });

  await step("8 the All view names the card's board", async () => {
    await a.selectOption(".board-select", { label: "All boards" });
    await a.waitForURL(/[?&]view=all(&|#|$)/, { timeout: TIMEOUT });
    await a.locator(".card .title-link", { hasText: "c2" }).click();
    await drawerShows(a, "c2");
    await a.waitForURL(/[?&]card=alpha%2Ftk_[0-9a-f]+(&|#|$)/, { timeout: TIMEOUT });
    if (params(a).get("view") !== "all" || params(a).has("b")) throw new Error(`expected the All view kept: ${a.url()}`);
    await a.reload({ waitUntil: "load" });
    await drawerShows(a, "c2");
    if (params(a).get("view") !== "all") throw new Error(`All view lost on reload: ${a.url()}`);
    await a.goBack({ waitUntil: "commit" });
    await drawerClosed(a);
    if (params(a).has("card") || params(a).get("view") !== "all") throw new Error(`after Back: ${a.url()}`);
  });

  await step("9 an old ?p= link still opens the board", async () => {
    await a.goto(`${base}?p=alpha${ticket}`, { waitUntil: "load" });
    await a.waitForURL(/[?&]b=alpha(&|#|$)/, { timeout: TIMEOUT });
    await hasTitle(a, "c1");
    if (params(a).has("p")) throw new Error(`?p= kept: ${a.url()}`);
  });

  if (dialogs.length) throw new Error(`unexpected dialogs: ${dialogs.join(" | ")}`);
  console.log("OK card-links");
} finally {
  await browser.close();
}
