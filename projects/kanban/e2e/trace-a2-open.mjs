import { monitorEventLoopDelay } from "node:perf_hooks";

// Keep renderer timestamps independent from Playwright receiving the console event.
export async function traceA2Open(page) {
  const started = Date.now();
  const eventLoop = monitorEventLoopDelay({ resolution: 100 });
  eventLoop.enable();
  const stamp = (label) => console.log(`A2 TRACE driver +${Date.now() - started}ms ${label}`);
  // Match the relative A2 stamps to the ISO timestamps in Playwright's debug log.
  if (process.env.TRACE_A2_PROTOCOL === "1") stamp(`clock:origin epoch_ms=${started}`);
  page.on("console", (msg) => {
    const text = msg.text();
    if (text.startsWith("A2 TRACE ")) console.log(`${text} (driver received +${Date.now() - started}ms)`);
  });
  await page.addInitScript((driverStart) => {
    const seen = new Set();
    const emit = (phase, detail = "", time = performance.now()) => {
      console.log(`A2 TRACE renderer +${Math.round(performance.timeOrigin + time - driverStart)}ms ${phase} ${detail}`);
    };
    const once = (phase, detail) => {
      if (seen.has(phase)) return;
      seen.add(phase);
      emit(phase, detail);
    };
    globalThis.riftpipeBoardOpenTrace = once;
    const navigation = performance.getEntriesByType("navigation")[0];
    once("document:init", `visibility=${document.visibilityState} ttfb=${navigation?.responseStart ? Math.round(navigation.responseStart) : "unknown"}`);
    document.addEventListener("DOMContentLoaded", () => once("document:dom-content-loaded"), { once: true });
    addEventListener("load", () => {
      const nav = performance.getEntriesByType("navigation")[0];
      once("document:load", `ttfb=${Math.round(nav.responseStart)} responseEnd=${Math.round(nav.responseEnd)}`);
    }, { once: true });
    new PerformanceObserver((list) => {
      for (const resource of list.getEntries()) {
        const kind = resource.name.endsWith(".wasm") ? "wasm"
          : resource.name.endsWith(".css") ? "css"
          : resource.name.endsWith(".js") ? "js" : null;
        if (kind) emit(`resource:${kind}`, `start=${Math.round(resource.startTime)} transfer=${resource.transferSize}`, resource.responseEnd);
      }
    }).observe({ type: "resource", buffered: true });
    if (typeof LockManager !== "undefined") {
      const request = LockManager.prototype.request;
      LockManager.prototype.request = function (name, ...args) {
        once("web-lock:request");
        const cb = args.pop();
        return request.call(this, name, ...args, (lock) => {
          once(lock ? "web-lock:acquired" : "web-lock:unavailable");
          return cb(lock);
        });
      };
    }
    globalThis.WebSocket = new Proxy(WebSocket, {
      construct(target, args, newTarget) {
        const socket = Reflect.construct(target, args, newTarget);
        once("relay:websocket:start");
        socket.addEventListener("open", () => once("relay:websocket:open"), { once: true });
        socket.addEventListener("error", () => once("relay:websocket:error"), { once: true });
        return socket;
      },
    });
    const observer = new MutationObserver(() => {
      const input = document.querySelector(".add-card input");
      if (!input || input.getClientRects().length === 0) return;
      once("board:ready", `webLocks=${seen.has("web-lock:request")}`);
      observer.disconnect();
    });
    observer.observe(document, { childList: true, subtree: true, attributes: true });
  }, started);

  // Observe the original selector calls without adding a browser round trip or changing the wait.
  const waitForSelector = page.waitForSelector;
  let attempts = 0;
  page.waitForSelector = async function (selector, options) {
    const attempt = ++attempts;
    stamp(`selector:start attempt=${attempt} selector=${JSON.stringify(selector)}`);
    try {
      const handle = await waitForSelector.call(this, selector, options);
      stamp(`selector:result attempt=${attempt} status=${handle ? "visible" : "no-handle"}`);
      return handle;
    } catch (error) {
      stamp(`selector:result attempt=${attempt} status=${error.name === "TimeoutError" ? "timeout" : "error"}`);
      throw error;
    }
  };
  return {
    stamp,
    done() {
      page.waitForSelector = waitForSelector;
      eventLoop.disable();
      stamp(`event-loop delay p99/max=${Math.round(eventLoop.percentile(99) / 1e6)}/${Math.round(eventLoop.max / 1e6)}ms`);
    },
  };
}
