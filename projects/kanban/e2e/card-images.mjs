// Card images e2e over the real sealed mesh: ![](attachments/x.png) in card markdown shows the
// card's own attachment from a blob: URL (revoked on close), a remote image stays a link and is
// never fetched, and a view-only device sees the image but gets no Edit / Insert.
import http from "node:http";
import { deflateSync } from "node:zlib";
import { launchBrowser, openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8170";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;
const wait = (ms) => new Promise((r) => setTimeout(r, ms));

const step = async (name, fn) => {
  try {
    await fn();
    console.log(`✓ ${name}`);
  } catch (err) {
    console.error(`FAIL ${name}: ${err instanceof Error ? err.message : String(err)}`);
    process.exitCode = 1;
    throw err;
  }
};

const CRC_TABLE = (() => {
  const t = new Uint32Array(256);
  for (let n = 0; n < 256; n++) {
    let c = n;
    for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    t[n] = c >>> 0;
  }
  return t;
})();
function crc32(buf) {
  let c = 0xffffffff;
  for (const b of buf) c = CRC_TABLE[(c ^ b) & 0xff] ^ (c >>> 8);
  return (c ^ 0xffffffff) >>> 0;
}
function chunk(type, data) {
  const len = Buffer.alloc(4);
  len.writeUInt32BE(data.length);
  const td = Buffer.concat([Buffer.from(type, "ascii"), data]);
  const crc = Buffer.alloc(4);
  crc.writeUInt32BE(crc32(td));
  return Buffer.concat([len, td, crc]);
}
function pngEncode(w, h, rgba) {
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(w, 0);
  ihdr.writeUInt32BE(h, 4);
  ihdr[8] = 8; // bit depth
  ihdr[9] = 6; // colour type RGBA
  const raw = Buffer.alloc((w * 4 + 1) * h);
  for (let y = 0; y < h; y++) {
    raw[y * (w * 4 + 1)] = 0;
    rgba.copy(raw, y * (w * 4 + 1) + 1, y * w * 4, (y + 1) * w * 4);
  }
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk("IHDR", ihdr),
    chunk("IDAT", deflateSync(raw)),
    chunk("IEND", Buffer.alloc(0)),
  ]);
}
/** A white 128×128 PNG with `tiles` ([[tx, ty], [r, g, b]]) filled. */
function picture(tiles = []) {
  const rgba = Buffer.alloc(128 * 128 * 4, 255);
  for (const [[tx, ty], [r, g, b]] of tiles) {
    for (let y = ty * 64; y < (ty + 1) * 64; y++) {
      for (let x = tx * 64; x < (tx + 1) * 64; x++) rgba.set([r, g, b, 255], (y * 128 + x) * 4);
    }
  }
  return pngEncode(128, 128, rgba);
}

// A tracker server that counts every hit (port 0 = random).
const hits = [];
const tracker = http.createServer((req, res) => {
  hits.push(req.url);
  res.writeHead(404);
  res.end();
});
await new Promise((r) => tracker.listen(0, "127.0.0.1", r));
const T = tracker.address().port;

const requests = [];
async function newPage(browser, tag) {
  const ctx = await browser.newContext({ viewport: { width: 1280, height: 900 } });
  ctx.on("request", (req) => requests.push(req.url()));
  const p = await ctx.newPage();
  p.on("dialog", (d) => void d.accept());
  p.on("pageerror", (e) => console.log(`${tag} pageerror:`, e.message));
  return p;
}
const hasCard = (page, title) =>
  page.evaluate((t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t), title);
async function waitCard(page, title, ms = 8000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    if (await hasCard(page, title)) return true;
    await wait(200);
  }
  return false;
}
async function joinView(browser, href, tag) {
  const p = await newPage(browser, tag);
  await p.goto(href, { waitUntil: "load" });
  await p.waitForSelector(".columns", { timeout: 20000 });
  return p;
}
// Share → General access → mode → Done.
async function setDial(page, mode) {
  await page.locator(".share-btn").click();
  await page.locator(".access-select").selectOption(mode);
  await wait(300);
  await page.locator(".share-close").click();
}
const openCard = async (page, title) => {
  await page.locator(".card .title-link", { hasText: title }).click();
  await page.waitForSelector("dialog.card-modal[open]", { timeout: TIMEOUT });
};
const imgMarker = 'img.md-img[data-attachment="pic.png"]';
const imgSel = `.detail-description-view ${imgMarker}`;
const replacementWidth = 64;
// The image is decoded from its current blob: URL, not from a previous request on the same img.
const waitWidth = (page, ms, width = 128) =>
  page.waitForFunction(
    ({ selector, width }) => {
      const img = document.querySelector(selector);
      return img?.src.startsWith("blob:") && img.currentSrc === img.src && img.complete && img.naturalWidth === width
        ? img.src : null;
    },
    { selector: imgSel, width },
    { timeout: ms },
  ).then((h) => h.jsonValue());
const fetchBlob = (page, src) => page.evaluate((u) => fetch(u).then((r) => r.ok, () => false), src);

// Observe from before an action; a late locator could only see the replacement.
const observeImage = (page) => page.locator(".detail-description-view").evaluateHandle((view, selector) => {
  let first = view.querySelector(selector);
  const observer = new MutationObserver((changes) => {
    for (const change of changes) {
      for (const node of change.addedNodes) {
        if (!(node instanceof Element)) continue;
        first = node.matches(selector) ? node : node.querySelector(selector);
        if (first) {
          observer.disconnect();
          return;
        }
      }
    }
  });
  if (!first) observer.observe(view, { childList: true, subtree: true });
  let decoded = 0;
  let blank = 0;
  let firstSrc;
  let frame;
  const sample = () => {
    const img = view.querySelector(selector);
    if (img?.naturalWidth > 0) {
      firstSrc ??= img.currentSrc;
      decoded++;
    } else if (decoded) blank++;
    frame = requestAnimationFrame(sample);
  };
  sample();
  return async () => {
    await new Promise((resolve) => requestAnimationFrame(resolve));
    cancelAnimationFrame(frame);
    observer.disconnect();
    const image = view.querySelector(selector);
    return { sameImage: !!first && first === image && firstSrc === image.currentSrc, decoded, blank };
  };
}, imgMarker);

async function imageObservation(observation, action) {
  const { sameImage, decoded, blank } = await observation.evaluate((finish) => finish());
  await observation.dispose();
  if (!decoded) throw new Error(`${action}: no decoded frames sampled`);
  if (!sameImage || blank) return `${action} rebuilt or hid the displayed image (${blank} blank frames)`;
}

const browser = await launchBrowser({ headless: true });
try {
  let a, b, c, d, ticket, cardId, insertedImage;

  await step("1 A hosts, B and C join, A claims, B asks and is approved", async () => {
    a = await newPage(browser, "A");
    await a.clock.install();
    await a.goto(base, { waitUntil: "load" });
    await openBoard(a, { timeout: 20000 });
    await a.waitForFunction(() => !!globalThis.riftpipe?.boardLink?.(), null, { timeout: 40000 });
    ticket = await a.evaluate(() => globalThis.riftpipe.boardLink());
    b = await newPage(browser, "B");
    await b.goto(base + "#" + ticket, { waitUntil: "load" });
    await openBoard(b, { timeout: 20000 });
    c = await newPage(browser, "C");
    await c.goto(base + "#" + ticket, { waitUntil: "load" });
    await openBoard(c, { timeout: 20000 });
    await wait(1500);
    const bId = (await b.evaluate(() => window.riftpipe.authState())).device;
    await a.locator(".lock-btn").click();
    await b.waitForSelector(".auth-status.no-access", { timeout: 15000 });
    await b.locator(".ask-btn").click();
    const approve = a.locator(".req", { hasText: bId.slice(0, 8) }).locator(".approve-btn");
    await approve.waitFor({ timeout: 15000 });
    await approve.click();
    await b.waitForSelector(".auth-status.editor", { timeout: 30000 });
  });

  await step("2 A adds a card with a task and remote image, attaches pic.png and Inserts it", async () => {
    const input = a.locator(".add-card input").first();
    await input.fill("img-card");
    await input.press("Enter");
    if (!(await waitCard(a, "img-card"))) throw new Error("card not added");
    await openCard(a, "img-card");
    cardId = new URL(a.url()).searchParams.get("card");
    if (!cardId) throw new Error("no card= in the URL");
    await a.setInputFiles(".attach-input", { name: "pic.png", mimeType: "image/png", buffer: picture() });
    await a.waitForSelector(".attachment-name >> text=pic.png", { timeout: 10000 });
    await a.locator(".detail-edit").click();
    await a.locator(".detail-description").fill(`- [ ] A task\n\n![remote](http://127.0.0.1:${T}/remote.png)`);
    await a.locator(".detail-edit-done").click();
    insertedImage = await observeImage(a);
    await a.locator(".attachment-insert").click();
  });

  await step("3 on A the image is a blob: URL and decodes", async () => {
    await waitWidth(a, 15000);
  });

  await step("4 saving Insert and a peer description edit keep the image decoded on A", async () => {
    if (!(await waitCard(b, "img-card", 30000))) throw new Error("B never got the card");
    await openCard(b, "img-card");
    await waitWidth(b, 30000); // B has the saved Insert, not just A's optimistic render.
    const insertIssue = await imageObservation(insertedImage, "saving Insert");
    const editedImage = await observeImage(a);
    await b.evaluate(async (path) => {
      const md = await window.riftpipe.readFile(path);
      await window.riftpipe.writeFile(path, `${md.trimEnd()}\n\nPeer description edit.\n`);
    }, `tickets/${cardId}/card.md`);
    await a.locator(".detail-description-view").getByText("Peer description edit.", { exact: true }).waitFor({ timeout: TIMEOUT });
    const editIssue = await imageObservation(editedImage, "peer description edit");
    const issues = [insertIssue, editIssue].filter(Boolean);
    if (issues.length) throw new Error(issues.join("; "));
  });

  await step("5 C never gets the card or its attachment", async () => {
    if (await waitCard(c, "img-card", 5000)) throw new Error("C shows the card");
    const r = await c.evaluate(async (id) => ({
      tickets: await window.riftpipe.listDir("tickets"),
      att: await window.riftpipe.listDir(`tickets/${id}/attachments`),
    }), cardId);
    if (r.tickets.includes(cardId)) throw new Error("C's tickets list has the card");
    if (JSON.stringify(r.att) !== "[]") throw new Error(`C's attachments: ${JSON.stringify(r.att)}`);
  });

  await step("6a auth refresh with unchanged permissions keeps the displayed blob URL", async () => {
    const before = await waitWidth(a, 15000);
    await a.clock.fastForward(2000); // App's auth poll, without sleeping.
    const after = await waitWidth(a, 15000);
    if (before !== after) throw new Error("auth refresh rebuilt the unchanged image");
    if (!(await fetchBlob(a, after))) throw new Error("auth refresh revoked the unchanged image");
  });

  await step("6b replacing an image revokes the old URL; closing revokes the displayed URL", async () => {
    const oldSrc = await waitWidth(a, 15000);
    await b.setInputFiles(".attach-input", {
      name: "pic.png", mimeType: "image/png",
      buffer: pngEncode(replacementWidth, replacementWidth, Buffer.alloc(replacementWidth ** 2 * 4, 255)),
    });
    await waitWidth(a, 30000, replacementWidth);
    // The old step would have called this revocation a failure even though A decoded its replacement.
    if (await fetchBlob(a, oldSrc)) throw new Error("the replaced blob URL is still fetchable");

    const { src, fetchableWhileOpen } = await a.waitForFunction(({ selector, width }) => {
      const img = document.querySelector(selector);
      const close = img?.closest("dialog[open]")?.querySelector(".drawer-close");
      if (!close || !img.src.startsWith("blob:") || img.currentSrc !== img.src || !img.complete || img.naturalWidth !== width) {
        return null;
      }
      // A peer update can replace the src between Playwright calls. Start fetching the
      // displayed URL and close in the same browser turn, so we probe the URL being closed.
      const src = img.src;
      const fetchable = fetch(src).then((r) => r.ok, () => false);
      close.click();
      return fetchable.then((fetchableWhileOpen) => ({ src, fetchableWhileOpen }));
    }, { selector: imgSel, width: replacementWidth }, { timeout: TIMEOUT }).then((h) => h.jsonValue());
    if (!fetchableWhileOpen) throw new Error("the displayed blob URL is already revoked while open");
    await a.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
    if (await fetchBlob(a, src)) throw new Error("the displayed blob URL is still fetchable after close");
  });

  await step("7 a viewer sees the image but gets no Edit, Insert or file picker", async () => {
    await setDial(a, "viewer");
    d = await joinView(browser, base + "#" + ticket, "D");
    await d.waitForSelector(".auth-status.view-only", { timeout: 40000 });
    if (!(await waitCard(d, "img-card", 30000))) throw new Error("D never got the card");
    await openCard(d, "img-card");
    await waitWidth(d, 30000, replacementWidth);
    if ((await d.locator(".detail-edit").count()) !== 0) throw new Error("viewer has Edit");
    if ((await d.locator(".attachment-insert").count()) !== 0) throw new Error("viewer has Insert");
    if ((await d.locator(".attach-input").count()) !== 0) throw new Error("viewer has the file picker");
  });

  await step("8 no tracker hits, no attachment bytes over HTTP, remote image is a link", async () => {
    await wait(1000);
    if (hits.length) throw new Error(`tracker hits: ${hits.join(", ")}`);
    const bad = requests.filter((u) => u.includes("/attachments/") || u.includes("pic.png") || u.includes(`127.0.0.1:${T}`));
    if (bad.length) throw new Error(`unexpected requests: ${bad.join(", ")}`);
    for (const [tag, pg] of [["A", a], ["B", b]]) {
      if (tag === "A") await openCard(pg, "img-card");
      await pg.locator(".detail-description-view a.md-remote-img").first().waitFor({ timeout: TIMEOUT })
        .catch(() => { throw new Error(`${tag} has no a.md-remote-img`); });
    }
  });

  await step("9 removing the image reference revokes its blob URL while the modal stays open", async () => {
    const src = await waitWidth(a, 15000, replacementWidth);
    await b.evaluate(async (path) => {
      const md = await window.riftpipe.readFile(path);
      await window.riftpipe.writeFile(path, md.replace("![pic.png](attachments/pic.png)", ""));
    }, `tickets/${cardId}/card.md`);
    await a.locator(imgSel).waitFor({ state: "detached", timeout: TIMEOUT });
    if (!(await a.locator("dialog.card-modal").evaluate((dialog) => dialog.open))) throw new Error("card modal closed");
    if (await fetchBlob(a, src)) throw new Error("the removed image's blob URL is still fetchable");
  });

  console.log("OK card-images");
} catch (e) {
  process.exitCode = 1;
} finally {
  await browser.close();
  tracker.close();
}
process.exit(process.exitCode ?? 0);
