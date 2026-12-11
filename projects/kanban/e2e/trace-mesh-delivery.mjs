const MARK = "mesh-delivery";
const epochNow = () => performance.timeOrigin + performance.now();

// Serialized into the probe page. MutationObserver sees the DOM at a microtask checkpoint;
// rAF marks a render opportunity, not proof of paint.
function observeMeshDom({ marker, boardOpen }) {
  const emitted = new Set();
  function mark(stage, target, detail) {
    const key = `${stage} ${target}`;
    if (emitted.has(key)) return;
    emitted.add(key);
    const now = performance.now();
    console.debug(marker, JSON.stringify({ stage, target, now, timeOrigin: performance.timeOrigin, detail }));
  }
  function sample(node, target) {
    mark("attached", target);
    if (emitted.has(`visible ${target}`)) return;
    const { width, height } = node.getBoundingClientRect();
    if (!width || !height || getComputedStyle(node).visibility === "hidden") return;
    mark("visible", target);
    requestAnimationFrame(() => mark("raf", target, document.visibilityState));
  }
  function inspect() {
    if (boardOpen) {
      for (const [selector, target] of [[".add-card input", "board-input"], [".first-board", "first-board"], [".board-columns-syncing", "syncing-columns"]]) {
        if (emitted.has(`visible ${target}`)) continue;
        for (const node of document.querySelectorAll(selector)) sample(node, target);
      }
    }
    for (const node of document.querySelectorAll(".card .title")) {
      const title = node.textContent.trim();
      if (title.startsWith("A2-tab-") || title.startsWith("B-to-tabs-")) sample(node, title);
    }
  }
  const observer = new MutationObserver(inspect);
  observer.observe(document, { childList: true, subtree: true, characterData: true, attributes: true, attributeFilter: ["class", "style", "hidden"] });
  if (boardOpen) {
    mark("init", "document");
    addEventListener("load", () => {
      const nav = performance.getEntriesByType("navigation")[0];
      mark("load", "document", nav && { ttfb: nav.responseStart, responseEnd: nav.responseEnd });
    }, { once: true });
  }
  inspect();
}

export async function traceMeshDelivery(page, pageName, { boardOpen = false, protocol = false } = {}) {
  const log = (source, payload, received = epochNow()) => console.log(`MESH DELIVERY ${JSON.stringify({ page: pageName, source, received, ...payload })}`);
  page.on("console", (message) => {
    const received = epochNow();
    const prefix = `${MARK} `;
    if (message.type() === "debug" && message.text().startsWith(prefix)) {
      log("playwright-console", JSON.parse(message.text().slice(prefix.length)), received);
    }
  });
  if (protocol) {
    const cdp = await page.context().newCDPSession(page);
    cdp.on("Runtime.consoleAPICalled", (event) => {
      const received = epochNow();
      if (event.type !== "debug" || event.args[0]?.value !== MARK) return;
      log("cdp-console", { ...JSON.parse(event.args[1].value), chromium: event.timestamp }, received);
    });
    await cdp.send("Runtime.enable");
    if (boardOpen) {
      cdp.on("Page.lifecycleEvent", ({ name, timestamp, frameId, loaderId }) => {
        if (["init", "DOMContentLoaded", "load", "firstPaint", "firstContentfulPaint"].includes(name)) {
          // This timestamp is Chromium monotonic seconds, unlike the console event's epoch ms.
          log("cdp-lifecycle", { name, monotonicSeconds: timestamp, frameId, loaderId });
        }
      });
      await cdp.send("Page.enable");
      await cdp.send("Page.setLifecycleEventsEnabled", { enabled: true });
    }
  }
  const args = { marker: MARK, boardOpen };
  if (boardOpen) await page.addInitScript(observeMeshDom, args);
  else await page.evaluate(observeMeshDom, args);

  // Observe exactly the original Playwright call and result, without another protocol request.
  const waitForSelector = page.waitForSelector;
  let attempt = 0;
  page.waitForSelector = async function (selector, options) {
    const wait = { attempt: ++attempt, selector, timeout: options?.timeout };
    log("wait-start", wait);
    try {
      const handle = await waitForSelector.call(this, selector, options);
      log("wait-end", { ...wait, status: handle ? "visible" : "no-handle" });
      return handle;
    } catch (error) {
      log("wait-end", { ...wait, status: error.name === "TimeoutError" ? "timeout" : "error" });
      throw error;
    }
  };
  return (stage, target) => log("driver", { stage, target });
}
