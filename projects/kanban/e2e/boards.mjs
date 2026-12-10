import { once } from "node:events";
import { createServer } from "node:http";
import { chromium } from "playwright";

/** The local iroh relay and pkarr relay this run uses instead of n0's relays and DNS
 *  (deploy/ci/hermetic-net.sh; the gate's smoke lane runs under it), or null. */
const IROH_NET = process.env.RIFTPIPE_IROH_RELAY
  ? { relay: process.env.RIFTPIPE_IROH_RELAY, pkarr: process.env.RIFTPIPE_IROH_PKARR || "" }
  : null;
const LOCAL_HOSTS = new Set(["127.0.0.1", "localhost", "[::1]"]);
const offMachine = (url) => /^(https?|wss?):$/.test(url.protocol) && !LOCAL_HOSTS.has(url.hostname);

// A context HTTP route disables Chromium's cache and pauses loopback traffic in Playwright too.
// Reject nonlocal requests in Chromium instead, so opening a sibling tab uses the normal cache.
async function startDenyProxy() {
  const blocked = (req) => console.log(`[hermetic] blocked ${req.url}`);
  const proxy = createServer((req, res) => {
    blocked(req);
    res.writeHead(403, { Connection: "close" }).end();
  });
  const denyTunnel = (req, socket) => {
    blocked(req);
    socket.end("HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
  };
  proxy.on("connect", denyTunnel);
  proxy.on("upgrade", denyTunnel);
  await once(proxy.listen(0, "127.0.0.1"), "listening");
  proxy.unref();
  return proxy;
}

/** Launch Chromium for a spec. In hermetic mode, only the exact loopback hosts bypass the
 * deny-only proxy. Make pages with `browser.newContext()` so they get the local relay URLs. */
export async function launchBrowser(opts = {}) {
  if (!IROH_NET) return await chromium.launch(opts);
  const proxy = await startDenyProxy();
  const browser = await chromium.launch({
    ...opts,
    args: [
      ...(opts.args || []),
      `--proxy-server=http://127.0.0.1:${proxy.address().port}`,
      // Subtract Chromium's implicit bypass for link-local, 127/8, *.localhost, etc.
      `--proxy-bypass-list=${["<-loopback>", ...LOCAL_HOSTS].join(";")}`,
    ],
  }).catch((error) => {
    proxy.close();
    throw error;
  });
  browser.once("disconnected", () => proxy.close());
  const newContext = browser.newContext.bind(browser);
  browser.newContext = async (options) => {
    const ctx = await newContext(options);
    await ctx.addInitScript((net) => {
      globalThis.riftpipeIrohNet = net;
    }, IROH_NET);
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
