// In-tab board switch over the real iroh mesh, both ways, with no reload: A
// hosts board A, C hosts board C. A pastes C's link into its hash (same tab ⇒
// same page-lifetime iroh Node, re-subscribed to C's topic, key never rebound),
// adds it to its list and must sync with C both ways; then A switches back to its
// own board from the switcher and must show only board A's cards again.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8151";
const base = `http://127.0.0.1:${PORT}/`;
const rnd = () => Math.random().toString(16).slice(2, 7);

async function addCard(pg, title) {
  const inp = pg.locator(".add-card input").first();
  await inp.fill(title);
  await inp.press("Enter");
  await pg.waitForSelector(`text=${title}`, { timeout: 10000 });
}

async function host(browser, tag) {
  const pg = await (await browser.newContext()).newPage();
  pg.on("pageerror", (e) => console.log(`${tag} pageerror:`, e.message));
  await pg.goto(base, { waitUntil: "load" });
  await openBoard(pg, { timeout: 20000 });
  await pg.waitForFunction(() => !!globalThis.riftpipe?.boardLink?.(), null, { timeout: 40000 });
  return pg;
}

const status = (pg) => pg.evaluate(() => globalThis.riftpipe.meshStatus());

const browser = await chromium.launch();
let code = 1;
try {
  const r = rnd();
  const a = await host(browser, "A");
  const ticketA = await a.evaluate(() => globalThis.riftpipe.boardLink());
  await addCard(a, "a-own-" + r);
  const c = await host(browser, "C");
  const ticketC = await c.evaluate(() => globalThis.riftpipe.boardLink());
  await addCard(c, "c-card-" + r);
  console.log("A and C each host their own board");

  // A → board C, same tab. The URL still says ?b=my-board, which A's list already has: the
  // Add-board dialog asks for a label, prefilled with a free one.
  await a.evaluate((t) => { location.hash = t; }, ticketC);
  await a.waitForSelector(".add-board-dialog", { timeout: 20000 });
  const label = await a.locator(".add-board-dialog input[name=board-slug]").inputValue();
  if (label !== "my-board-2") throw new Error(`the Add-board dialog should propose my-board-2, got ${JSON.stringify(label)}`);
  await a.locator(".add-board-dialog button[type=submit]").click();
  await a.waitForURL(/[?&]b=my-board-2/, { timeout: 20000 });
  // The pasted link is stored, then dropped from the address bar.
  if (new URL(a.url()).hash !== "" || a.url().includes(ticketC)) throw new Error(`board C's link left in the URL: ${a.url()}`);
  await a.waitForSelector(`text=c-card-${r}`, { timeout: 45000 });
  await addCard(a, "a-in-c-" + r);
  await c.waitForSelector(`text=a-in-c-${r}`, { timeout: 45000 });
  console.log("A switched to board C and syncs both ways:", JSON.stringify(await status(a)));

  // A → back to board A, same tab, from the switcher.
  await a.selectOption(".board-select", "b:my-board");
  await a.waitForURL(/[?&]b=my-board(&|$)/, { timeout: 20000 });
  await a.waitForFunction((t) => globalThis.riftpipe.boardLink() === t, ticketA, { timeout: 20000 });
  if (new URL(a.url()).hash !== "") throw new Error(`a board link in the URL: ${a.url()}`);
  await a.waitForSelector(`text=a-own-${r}`, { timeout: 30000 });
  await a.waitForTimeout(3000);
  const leaked = await a.locator(`text=c-card-${r}`).count();
  if (leaked !== 0) throw new Error(`board C's card is still shown on board A (${leaked})`);
  // Board A has no peer now: the pill must say so, not keep board C's "connected".
  const pill = (await a.locator(".mesh-status").textContent()) ?? "";
  if (!pill.includes("waiting")) throw new Error(`stale status pill after the switch back: "${pill}"`);
  console.log("A switched back to board A; board C's cards are gone; pill:", pill);

  console.log("PASS: in-tab board switch both ways — no reload, no rebind");
  code = 0;
} catch (e) {
  console.log("FAIL:", e.message);
} finally {
  await browser.close();
}
process.exit(code);
