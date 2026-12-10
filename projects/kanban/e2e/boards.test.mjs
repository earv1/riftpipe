import assert from "node:assert/strict";
import { once } from "node:events";
import { createServer } from "node:http";
import { test } from "node:test";
import { launchBrowser } from "./boards.mjs";

test("launchBrowser blocks nonlocal traffic and keeps the same-profile HTTP cache", async (t) => {
  assert.ok(process.env.RIFTPIPE_IROH_RELAY, "run under deploy/ci/hermetic-net.sh");
  const log = console.log.bind(console);
  const blocked = [];
  t.mock.method(console, "log", (message, ...args) => {
    if (typeof message === "string" && message.startsWith("[hermetic] blocked ")) {
      blocked.push(message.slice("[hermetic] blocked ".length));
    }
    log(message, ...args);
  });

  let assetRequests = 0;
  const server = createServer((req, res) => {
    if (req.url === "/app.js") {
      assetRequests++;
      res.writeHead(200, { "Content-Type": "text/javascript", "Cache-Control": "public, max-age=3600, immutable" });
      res.end("document.body.textContent = 'Board ready';");
    } else {
      res.writeHead(200, { "Content-Type": "text/html", "Cache-Control": "no-store" });
      res.end('<!doctype html><body><script src="/app.js"></script></body>');
    }
  });
  // Make the other 127/8 address and mapped hostname reachable if the proxy or its bypass rule is broken.
  await once(server.listen(0, "0.0.0.0"), "listening");
  const { port } = server.address();
  const origin = `http://127.0.0.1:${port}`;
  const hostname = `http://not-loopback.test:${port}`;
  const externalTls = `https://192.0.2.1:${port}/tls`;
  let browser;
  try {
    browser = await launchBrowser({ args: ["--host-resolver-rules=MAP not-loopback.test 127.0.0.1"] });
    const context = await browser.newContext();
    const first = await context.newPage();
    const sameProfile = await context.newPage();
    const probe = await context.newPage();
    assert.equal((await first.goto(origin)).status(), 200);
    await first.getByText("Board ready").waitFor();
    assert.equal((await sameProfile.goto(origin)).status(), 200);
    await sameProfile.getByText("Board ready").waitFor();

    // Check the reachable controls before attempting addresses that must never receive traffic.
    for (const url of [
      `http://127.0.0.2:${port}/blocked`,
      `${hostname}/blocked`,
      `http://also.localhost:${port}/blocked`,
      `http://0.0.0.0:${port}/blocked`,
      `http://169.254.169.254:${port}/blocked`,
      `http://[fe80::1]:${port}/blocked`,
      `http://192.0.2.1:${port}/blocked`,
      externalTls,
    ]) {
      const response = await probe.goto(url).catch((error) => {
        assert.match(error.message, /net::ERR_(?:TUNNEL_CONNECTION_FAILED|INTERNET_DISCONNECTED)/);
        return null;
      });
      assert.ok(!response || response.status() === 403, `unexpected response from ${url}`);
      const proxyTarget = new URL(url).protocol === "https:" ? new URL(url).host : url;
      assert.ok(blocked.includes(proxyTarget) || blocked.includes(url), `${url} did not hit the network guard`);
    }

    const failedSubresources = await sameProfile.evaluate(async (hostname) => {
      const element = (tag) => new Promise((resolve) => {
        const el = document.createElement(tag);
        el.onload = () => resolve(false);
        el.onerror = () => resolve(true);
        el.src = `${hostname}/${tag}`;
        document.body.append(el);
      });
      const fetchBlocked = fetch(`${hostname}/fetch`).then((r) => !r.ok, () => true);
      const websocketBlocked = new Promise((resolve) => {
        const ws = new WebSocket(hostname.replace(/^http/, "ws") + "/socket");
        ws.onclose = ws.onerror = () => resolve(true);
        ws.onopen = () => resolve(false);
      });
      return await Promise.all([element("img"), element("script"), fetchBlocked, websocketBlocked]);
    }, hostname);
    assert.deepEqual(failedSubresources, [true, true, true, true]);
    for (const url of ["img", "script", "fetch"].map((path) => `${hostname}/${path}`).concat(hostname.replace(/^http/, "ws") + "/socket")) {
      assert.ok(blocked.includes(url), `${url} did not hit the network guard`);
    }

    assert.equal(assetRequests, 1, "a second tab should reuse the first tab's cacheable script");
  } finally {
    try { await browser?.close(); } finally { server.close(); }
  }
});
