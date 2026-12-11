import assert from "node:assert/strict";
import { EventEmitter, once } from "node:events";
import { test } from "node:test";
import { launchBrowser } from "./boards.mjs";
import { traceMeshDelivery } from "./trace-mesh-delivery.mjs";

const PREFIX = "MESH DELIVERY ";

// This is a probe contract, not a mesh timing test: load must not affect its assertions.
test("the mesh probe pairs a renderer mutation with both drivers without replacing selector results", async (t) => {
  const records = [];
  const events = new EventEmitter();
  const log = console.log;
  t.mock.method(console, "log", (line, ...args) => {
    if (typeof line !== "string" || !line.startsWith(PREFIX)) return log(line, ...args);
    const record = JSON.parse(line.slice(PREFIX.length));
    records.push(record);
    events.emit(`${record.source}:${record.stage ?? record.name}:${record.target}`, record);
  });
  const receive = (source, stage, target) => once(events, `${source}:${stage}:${target}`, { signal: AbortSignal.timeout(20000) })
    .then(([record]) => record);
  const browser = await launchBrowser();
  try {
    const page = await (await browser.newContext()).newPage();
    await traceMeshDelivery(page, "A2", { boardOpen: true, protocol: true });
    const html = "<div class=add-card><input value=board></div>";
    const [cdpBoard, playwrightBoard] = await Promise.all([
      receive("cdp-console", "visible", "board-input"),
      receive("playwright-console", "visible", "board-input"),
      receive("cdp-lifecycle", "load"),
      page.goto(`data:text/html,${encodeURIComponent(html)}`),
    ]);
    assert.equal(cdpBoard.now, playwrightBoard.now);
    assert.equal(cdpBoard.timeOrigin, playwrightBoard.timeOrigin);
    assert.ok(Number.isFinite(cdpBoard.chromium));
    const board = await page.waitForSelector(".add-card input", { timeout: 20000 });
    assert.equal(await board.getAttribute("value"), "board");

    const title = "B-to-tabs-probe";
    const [cdpCard, playwrightCard, card] = await Promise.all([
      receive("cdp-console", "visible", title),
      receive("playwright-console", "visible", title),
      page.waitForSelector(`text=${title}`, { timeout: 20000 }),
      page.evaluate((title) => { document.body.insertAdjacentHTML("beforeend", `<div class=card><span class=title>${title}</span></div>`); }, title),
    ]);
    assert.equal(cdpCard.now, playwrightCard.now);
    assert.equal(await card.textContent(), title);
    await assert.rejects(page.waitForSelector(".missing", { timeout: 60 }), { name: "TimeoutError" });
    assert.deepEqual(records.filter((r) => r.source === "wait-end").map((r) => [r.attempt, r.timeout, r.status]), [
      [1, 20000, "visible"], [2, 20000, "visible"], [3, 60, "timeout"],
    ]);
  } finally {
    await browser.close();
  }
});
