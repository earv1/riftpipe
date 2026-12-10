import { chromium } from "playwright";

/** The local iroh relay and pkarr relay this run uses instead of n0's relays and DNS
 *  (deploy/ci/hermetic-net.sh; the gate's smoke lane runs under it), or null. */
const IROH_NET = process.env.RIFTPIPE_IROH_RELAY
  ? { relay: process.env.RIFTPIPE_IROH_RELAY, pkarr: process.env.RIFTPIPE_IROH_PKARR || "" }
  : null;
const LOCAL_HOSTS = new Set(["127.0.0.1", "localhost", "[::1]"]);
const offMachine = (url) => /^(https?|wss?):$/.test(url.protocol) && !LOCAL_HOSTS.has(url.hostname);

/** Launch Chromium for a spec. Under deploy/ci/hermetic-net.sh, every context the spec makes with
 *  `browser.newContext()` gets the local relays (`globalThis.riftpipeIrohNet`, read by the app's
 *  connectPeer) and aborts each request and WebSocket to another host, printing
 *  `[hermetic] blocked <url>`. Otherwise this is `chromium.launch(opts)`. Make pages with
 *  `browser.newContext()`, not `browser.newPage()`. */
export async function launchBrowser(opts = {}) {
  const browser = await chromium.launch(opts);
  if (!IROH_NET) return browser;
  const newContext = browser.newContext.bind(browser);
  browser.newContext = async (options) => {
    const ctx = await newContext(options);
    await ctx.addInitScript((net) => {
      globalThis.riftpipeIrohNet = net;
    }, IROH_NET);
    await ctx.route(offMachine, (route) => {
      console.log(`[hermetic] blocked ${route.request().url()}`);
      return route.abort("internetdisconnected");
    });
    await ctx.routeWebSocket(offMachine, (ws) => {
      console.log(`[hermetic] blocked ${ws.url()}`);
      ws.close();
    });
    return ctx;
  };
  return browser;
}

// Shared e2e helpers: one board per tree. A browser with no board yet shows the first-board form;
// a test names its first board "My Board" (slug "my-board") before it touches cards.

/** The local slug of the board every single-board e2e works in (named "My Board"). */
export const BOARD = "my-board";

/** A path inside the live board's OPFS tree: the board is the tree root, so no slug prefix. */
export const boardPath = (...parts) => parts.join("/");

/** Wait until `page` shows a board's columns. On a browser with no board yet (the first-board
 *  form, `.first-board`), submit it with its default name "My Board" first. A page opened on a
 *  board link joins that board and never shows the form. */
export async function openBoard(page, { timeout = 20000 } = {}) {
  await page.waitForSelector(".add-card input, .first-board", { timeout });
  if (!(await page.locator(".add-card input").count()) && (await page.locator(".first-board").count())) {
    await page.locator(".first-board button[type=submit]").click();
  }
  await page.waitForSelector(".add-card input", { timeout });
}
