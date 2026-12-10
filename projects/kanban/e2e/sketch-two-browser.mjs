// Two real browsers sketch on the same card over the iroh mesh (see run-sketch.sh):
//   1. Live: A holds the mouse down mid-stroke until B already shows it.
//   2. Concurrent: A and B draw at the same time; both end with the same 3 strokes.
//   3. Erase: A erases B's stroke; both drop to 2.
//   4. Undo: A undoes the erase (both back to 3), then its own last stroke (both 2; the
//      hidden stroke is A's).
//   5. Export: A downloads a 1600×1000 PNG.
//   6. Reopen: A closes and reopens the card and draws again; its earlier strokes survive.
//   7. Save: A saves the sketch to the card; B's drawer lists the `sketch-*.png` attachment
//      (it travels as a tile-merged image).
// SHOTS=<dir> saves screenshots of each stage there.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";
import { readFileSync, mkdirSync, copyFileSync } from "fs";
import { join } from "path";

const PORT = process.env.PORT || "8162";
const SHOTS = process.env.SHOTS || "";
const base = `http://127.0.0.1:${PORT}/`;
const rnd = Math.random().toString(16).slice(2, 7);
const TITLE = `sketch-${rnd}`;

if (SHOTS) mkdirSync(SHOTS, { recursive: true });
async function shot(pg, name) {
  if (!SHOTS) return;
  await pg.locator(".drawer").screenshot({ path: join(SHOTS, name) });
  console.log(`  screenshot ${join(SHOTS, name)}`);
}

function wirePage(pg, tag) {
  pg.on("dialog", (d) => d.accept());
  pg.on("pageerror", (e) => console.log(`[${tag}] pageerror:`, e.message));
  pg.on("console", (m) => { if (m.type() === "error") console.log(`[${tag}] console:`, m.text()); });
  return pg;
}

const strokes = (pg) => pg.evaluate(() => {
  const c = document.querySelector(".sketch-canvas");
  return { n: Number(c?.dataset.strokes ?? -1), ids: c?.dataset.strokeIds ?? "" };
});
/** Wait until `pg` shows exactly `n` strokes (or at least `n`, with `atLeast`). */
const waitStrokes = (pg, n, atLeast = false) =>
  pg.waitForFunction(
    ([n, atLeast]) => {
      const v = Number(document.querySelector(".sketch-canvas")?.dataset.strokes ?? -1);
      return atLeast ? v >= n : v === n;
    },
    [n, atLeast],
    { timeout: 30000, polling: 200 },
  );
/** Wait until A and B show `n` strokes with identical ids. */
async function waitBoth(a, b, n, what) {
  try {
    await Promise.all([waitStrokes(a, n), waitStrokes(b, n)]);
    const end = Date.now() + 30000;
    while (Date.now() < end) {
      const [sa, sb] = [await strokes(a), await strokes(b)];
      if (sa.n === n && sb.n === n && sa.ids === sb.ids) return sa.ids.split(",").filter(Boolean);
      await a.waitForTimeout(200);
    }
  } catch (e) {
    throw new Error(`${what}: A=${JSON.stringify(await strokes(a))} B=${JSON.stringify(await strokes(b))} (${e.message})`);
  }
  throw new Error(`${what}: ids differ — A=${JSON.stringify(await strokes(a))} B=${JSON.stringify(await strokes(b))}`);
}

async function boxOf(pg) {
  const c = pg.locator(".sketch-canvas");
  await c.scrollIntoViewIfNeeded();
  return await c.boundingBox();
}
const pt = (box, [fx, fy]) => [box.x + fx * box.width, box.y + fy * box.height];
/** A mouse stroke from `from` to `to` (fractions of the canvas box), in 12 steps. */
async function draw(pg, from, to) {
  const box = await boxOf(pg);
  const [x0, y0] = pt(box, from);
  const [x1, y1] = pt(box, to);
  await pg.mouse.move(x0, y0);
  await pg.mouse.down();
  for (let i = 1; i <= 12; i++) await pg.mouse.move(x0 + ((x1 - x0) * i) / 12, y0 + ((y1 - y0) * i) / 12);
  await pg.mouse.up();
}

/** Pick the pen colour (`null` keeps it) and width through the toolbar controls. */
async function setPen(pg, color, width) {
  if (color) await pg.locator(".sketch-color").fill(color);
  await pg.locator(".sketch-width").evaluate((el, w) => {
    el.value = String(w);
    el.dispatchEvent(new Event("input", { bubbles: true }));
  }, width);
}

async function addCard(pg, title) {
  const inp = pg.locator(".add-card input").first();
  await inp.fill(title);
  await inp.press("Enter");
  await pg.waitForSelector(`.card .title >> text=${title}`, { timeout: 10000 });
}
async function openCard(pg, title) {
  await pg.locator(".card .title-link", { hasText: title }).click();
  // The canvas shows on demand (it starts shown when the card has a sketch).
  await pg.waitForSelector(".drawer .sketch-toggle", { timeout: 10000 });
  await pg.evaluate(() => {
    const b = document.querySelector(".drawer .sketch-toggle");
    if (b.getAttribute("aria-expanded") === "false") b.click();
  });
  await pg.waitForSelector(".drawer .sketch-canvas", { timeout: 10000 });
}

const browser = await chromium.launch();
let code = 1;
try {
  const viewport = { width: 1280, height: 1100 };
  const a = wirePage(await (await browser.newContext({ viewport, acceptDownloads: true })).newPage(), "A");
  await a.goto(base, { waitUntil: "load" });
  await openBoard(a, { timeout: 20000 });
  await a.waitForFunction(() => !!globalThis.riftpipe?.boardLink?.(), null, { timeout: 60000 });
  const ticket = await a.evaluate(() => globalThis.riftpipe.boardLink());
  console.log(`A hosting (${ticket.length}-char ticket)`);

  const b = wirePage(await (await browser.newContext({ viewport })).newPage(), "B");
  await b.goto(base + "#" + ticket, { waitUntil: "load" });
  await openBoard(b, { timeout: 20000 });
  await b.waitForTimeout(4000);

  await addCard(a, TITLE);
  await b.waitForSelector(`.card .title >> text=${TITLE}`, { timeout: 60000 });
  await openCard(a, TITLE);
  await openCard(b, TITLE);
  console.log(`✓ both opened card "${TITLE}"`);
  // Distinct pens: A thick blue (the default colour), B a red pen.
  await setPen(a, null, 10);
  await setPen(b, "#e53935", 14);

  // 1. Live: A holds the button mid-stroke until B shows the stroke.
  {
    const box = await boxOf(a);
    const [x0, y0] = pt(box, [0.1, 0.1]);
    const [x1, y1] = pt(box, [0.4, 0.15]);
    await a.mouse.move(x0, y0);
    await a.mouse.down();
    for (let i = 1; i <= 6; i++) await a.mouse.move(x0 + ((x1 - x0) * i) / 12, y0 + ((y1 - y0) * i) / 12);
    await waitStrokes(b, 1, true);
    console.log("✓ live: B shows A's stroke while A is still drawing");
    await shot(b, "01-live-stroke-on-B.png");
    for (let i = 7; i <= 12; i++) await a.mouse.move(x0 + ((x1 - x0) * i) / 12, y0 + ((y1 - y0) * i) / 12);
    await a.mouse.up();
  }
  const [live] = await waitBoth(a, b, 1, "after the live stroke");
  const aWriter = live.slice(0, live.lastIndexOf("."));

  // 2. Concurrent strokes from both browsers.
  await Promise.all([draw(a, [0.1, 0.6], [0.3, 0.8]), draw(b, [0.6, 0.2], [0.9, 0.3])]);
  const three = await waitBoth(a, b, 3, "after concurrent strokes");
  console.log(`✓ concurrent: both show the same 3 strokes ${JSON.stringify(three)}`);
  await shot(a, "02-two-browsers-drawing-A.png");
  await shot(b, "02-two-browsers-drawing-B.png");

  // 3. A erases B's stroke.
  await a.click(".sketch-tool-eraser");
  await draw(a, [0.6, 0.2], [0.9, 0.3]);
  const afterErase = await waitBoth(a, b, 2, "after the erase");
  if (afterErase.some((id) => !id.startsWith(aWriter + "."))) throw new Error(`the erase hid the wrong stroke: ${afterErase}`);
  console.log("✓ erase: A erased B's stroke on both");
  await shot(b, "03-after-erase-B.png");

  // 4. Undo the erase, then A's last stroke.
  await a.click(".sketch-undo");
  await waitBoth(a, b, 3, "after undoing the erase");
  console.log("✓ undo #1 restored B's stroke on both");
  await a.click(".sketch-undo");
  const afterUndo = await waitBoth(a, b, 2, "after undoing A's stroke");
  const hidden = three.filter((id) => !afterUndo.includes(id));
  if (hidden.length !== 1 || !hidden[0].startsWith(aWriter + ".")) throw new Error(`undo #2 hid ${hidden}, not A's stroke`);
  console.log(`✓ undo #2 hid A's own stroke ${hidden[0]} on both`);
  await shot(a, "04-after-undo-A.png");

  // 5. Export.
  const [dl] = await Promise.all([a.waitForEvent("download"), a.click(".sketch-export")]);
  const file = await dl.path();
  const png = readFileSync(file);
  const sig = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];
  if (!sig.every((v, i) => png[i] === v)) throw new Error("the export is not a PNG");
  const w = png.readUInt32BE(16), h = png.readUInt32BE(20);
  if (w !== 1600 || h !== 1000) throw new Error(`the export is ${w}×${h}, not 1600×1000`);
  if (!/^sketch-tk_[0-9a-f]+\.png$/.test(dl.suggestedFilename())) throw new Error(`unexpected export name ${dl.suggestedFilename()}`);
  if (SHOTS) copyFileSync(file, join(SHOTS, "05-export.png"));
  console.log(`✓ export: ${dl.suggestedFilename()} is a 1600×1000 PNG (${png.length} bytes)`);

  // 6. Reopen: closing and reopening the card on A keeps A's earlier strokes for everyone, and
  //    A's next stroke continues its log (a fresh, empty log would overwrite — delete — them).
  await a.click(".drawer-close");
  await a.waitForSelector(".drawer", { state: "detached", timeout: 10000 });
  await openCard(a, TITLE);
  await waitStrokes(a, afterUndo.length);
  await draw(a, [0.5, 0.75], [0.7, 0.9]);
  const reopened = await waitBoth(a, b, afterUndo.length + 1, "after reopening the card and drawing");
  if (!afterUndo.every((id) => reopened.includes(id))) {
    throw new Error(`reopening lost earlier strokes: had ${afterUndo}, now ${reopened}`);
  }
  const fresh = reopened.filter((id) => !afterUndo.includes(id));
  if (fresh.length !== 1 || three.includes(fresh[0]) || !fresh[0].startsWith(aWriter + ".")) {
    throw new Error(`the stroke after reopening reused an id or isn't A's: ${fresh}`);
  }
  console.log(`✓ reopen: A's earlier strokes survive on both; the new stroke ${fresh[0]} continues A's log`);
  await shot(b, "06-after-reopen-B.png");

  // 7. Save to the card: B's drawer lists the new attachment.
  await a.click(".sketch-save");
  await b.waitForFunction(
    () => Array.from(document.querySelectorAll(".drawer .attachment-name")).some((e) => /^sketch-.*\.png$/.test(e.textContent?.trim() ?? "")),
    null,
    { timeout: 30000, polling: 200 },
  );
  await b.waitForSelector(".drawer img.attachment-img", { timeout: 30000 });
  console.log("✓ save: A's sketch reached B as a sketch-*.png card attachment");
  await shot(b, "07-saved-sketch-attachment-B.png");

  console.log("PASS");
  code = 0;
} catch (e) {
  console.log("FAIL:", e.message);
} finally {
  await browser.close();
}
process.exit(code);
