// A board is usable at once with no relay: every request and WebSocket to a host other than
// the local preview fails (n0's relays and DNS included), and a fresh browser still creates
// its first board, adds a card, and reopens it after a reload, each well inside the 20 s the
// host used to wait for a relay address before showing the board.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8184";
const base = `http://127.0.0.1:${PORT}/`;
// Under the old 20 s relay wait, so a board that waits for the relay fails here.
const OPEN_TIMEOUT = 15000;
const rnd = () => Math.random().toString(16).slice(2, 7);

const browser = await chromium.launch();
let code = 1;
try {
  const ctx = await browser.newContext();
  const offMachine = (url) => url.hostname !== "127.0.0.1";
  await ctx.route(offMachine, (route) => route.abort("internetdisconnected"));
  await ctx.routeWebSocket(offMachine, (ws) => ws.close());
  const page = await ctx.newPage();
  page.on("pageerror", (e) => console.log("pageerror:", e.message));
  await page.goto(base, { waitUntil: "load" });

  let t0 = Date.now();
  await openBoard(page, { timeout: OPEN_TIMEOUT });
  console.log(`✓ first board open with no relay in ${Date.now() - t0} ms`);
  const link = await page.evaluate(() => globalThis.riftpipe.boardLink());
  if (!link) throw new Error("the new board has no link");

  const title = "offline-" + rnd();
  const input = page.locator(".add-card input").first();
  await input.fill(title);
  await input.press("Enter");
  await page.waitForSelector(`text=${title}`, { timeout: 10000 });
  console.log("✓ added a card");

  t0 = Date.now();
  await page.reload({ waitUntil: "load" });
  await openBoard(page, { timeout: OPEN_TIMEOUT });
  await page.waitForSelector(`text=${title}`, { timeout: 10000 });
  console.log(`✓ reopened the board with its card after a reload in ${Date.now() - t0} ms`);

  console.log("PASS: a board is usable at once with no relay");
  code = 0;
} catch (e) {
  console.log("FAIL:", e.message);
} finally {
  await browser.close();
}
process.exit(code);
