// A kanban PNG attachment edited concurrently in a browser and on the CLI's disk keeps both
// edits: `.png` files merge as 64×64-tile images (see run-image-merge.sh).
//   1. Browser A hosts; the CLI joins with `riftpipe connect <href> <dir>`.
//   2. A attaches a white 128×128 pic.png to a new card; the CLI receives it.
//   3. The CLI is SIGSTOPped (< 1 s, under the QUIC idle timeout). Meanwhile its copy gets
//      tile (0,0) red on disk, and A re-uploads pic.png with tile (1,1) blue.
//   4. After SIGCONT both the CLI's file and A's rendered attachment show red AND blue.
//   5. A re-uploads its old copy (no red): the merged red tile is kept on both.
//   6. An undecodable .png upload is flagged "not synced" in A's drawer and never syncs.
// SHOTS=<dir> saves a screenshot of A's drawer with the merged image.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";
import { spawn } from "child_process";
import { readdirSync, existsSync, readFileSync, writeFileSync, mkdirSync } from "fs";
import { join } from "path";
import { deflateSync } from "zlib";
import { setTimeout as sleep } from "timers/promises";

const PORT = process.env.PORT || "8163";
const NDIR = process.env.NDIR;
const BIN = process.env.BIN || "./target/debug/riftpipe";
const SHOTS = process.env.SHOTS || "";
const base = `http://127.0.0.1:${PORT}/`;
const rnd = Math.random().toString(16).slice(2, 7);
const TITLE = `img-${rnd}`;

// --- A minimal PNG encoder: RGBA8, filter 0 rows, one IDAT.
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
const RED = [255, 0, 0];
const BLUE = [0, 0, 255];

function wirePage(pg, tag) {
  pg.on("dialog", (d) => d.accept());
  pg.on("pageerror", (e) => console.log(`[${tag}] pageerror:`, e.message));
  pg.on("console", (m) => { if (m.type() === "error") console.log(`[${tag}] console:`, m.text()); });
  return pg;
}
async function waitPath(fn, what, ms = 60000) {
  const end = Date.now() + ms;
  while (Date.now() < end) { if (fn()) return; await sleep(200); }
  throw new Error(what);
}
function cardIdByTitle(title) {
  try {
    for (const t of readdirSync(join(NDIR, "tickets"))) {
      const p = join(NDIR, "tickets", t, "card.md");
      if (existsSync(p) && readFileSync(p, "utf8").split("\n").some((l) => l.trim() === `# ${title}`)) return t;
    }
  } catch {}
  return null;
}

/** Decode PNG bytes in the page: its size and the colours at (10,10) and (70,70). */
const probeBytes = (pg, bytes) =>
  pg.evaluate(async (arr) => {
    try {
      const bmp = await createImageBitmap(new Blob([new Uint8Array(arr)], { type: "image/png" }), {
        colorSpaceConversion: "none",
        premultiplyAlpha: "none",
      });
      const c = new OffscreenCanvas(bmp.width, bmp.height);
      const ctx = c.getContext("2d");
      ctx.drawImage(bmp, 0, 0);
      const d = ctx.getImageData(0, 0, bmp.width, bmp.height).data;
      const at = (x, y) => Array.from(d.slice((y * bmp.width + x) * 4, (y * bmp.width + x) * 4 + 3));
      return { w: bmp.width, h: bmp.height, a: at(10, 10), b: at(70, 70) };
    } catch (e) {
      return { error: String(e) };
    }
  }, [...bytes]);
/** The same probe over A's rendered `img.attachment-img`. */
const probeImg = (pg) =>
  pg.evaluate(async () => {
    const img = document.querySelector("img.attachment-img");
    if (!img) return { error: "no attachment image" };
    if (!img.complete || !img.naturalWidth) await img.decode().catch(() => {});
    if (!img.naturalWidth) return { error: "not decoded" };
    const c = new OffscreenCanvas(img.naturalWidth, img.naturalHeight);
    const ctx = c.getContext("2d");
    ctx.drawImage(img, 0, 0);
    const d = ctx.getImageData(0, 0, img.naturalWidth, img.naturalHeight).data;
    const at = (x, y) => Array.from(d.slice((y * img.naturalWidth + x) * 4, (y * img.naturalWidth + x) * 4 + 3));
    return { w: img.naturalWidth, h: img.naturalHeight, a: at(10, 10), b: at(70, 70) };
  });
const same = (x, y) => JSON.stringify(x) === JSON.stringify(y);
const merged = (p) => p && !p.error && p.w === 128 && p.h === 128 && same(p.a, RED) && same(p.b, BLUE);

const browser = await chromium.launch();
let cli = null;
let cliOut = "";
let code = 1;
try {
  const a = wirePage(await (await browser.newContext({ viewport: { width: 1280, height: 1100 } })).newPage(), "A");
  await a.goto(base, { waitUntil: "load" });
  await openBoard(a, { timeout: 20000 });
  await a.waitForFunction(() => !!globalThis.riftpipe?.boardLink?.(), null, { timeout: 60000 });
  const href = await a.evaluate(() => globalThis.riftpipe.shareLink()); // the Share dialog's invite
  console.log("A hosting");

  cli = spawn(BIN, ["connect", href, NDIR], { stdio: ["ignore", "pipe", "pipe"] });
  cli.stdout.on("data", (d) => { cliOut += d; process.stdout.write("[cli] " + d); });
  cli.stderr.on("data", (d) => process.stdout.write("[cli!] " + d));
  cli.on("exit", (c, s) => console.log("[cli] exited:", c ?? s));
  await sleep(5000);

  // 2. A attaches the base picture; the CLI receives it.
  const inp = a.locator(".add-card input").first();
  await inp.fill(TITLE);
  await inp.press("Enter");
  await a.waitForSelector(`.card .title >> text=${TITLE}`, { timeout: 10000 });
  await a.locator(".card .title-link", { hasText: TITLE }).click();
  await a.waitForSelector(".drawer .attach-input", { timeout: 10000 });
  await a.setInputFiles(".attach-input", { name: "pic.png", mimeType: "image/png", buffer: picture() });
  await a.waitForSelector(".drawer .attachment-name >> text=pic.png", { timeout: 10000 });
  let id = null;
  await waitPath(() => (id = cardIdByTitle(TITLE)), "the CLI never received the card");
  const cliPic = join(NDIR, "tickets", id, "attachments", "pic.png");
  await waitPath(() => existsSync(cliPic), "the CLI never received pic.png");
  await sleep(1000);
  console.log(`✓ the CLI holds ${cliPic}`);

  // 3. Concurrent edits while the CLI is stopped.
  const t0 = Date.now();
  process.kill(cli.pid, "SIGSTOP");
  writeFileSync(cliPic, picture([[[0, 0], RED]]));
  await a.setInputFiles(".attach-input", { name: "pic.png", mimeType: "image/png", buffer: picture([[[1, 1], BLUE]]) });
  await sleep(300);
  process.kill(cli.pid, "SIGCONT");
  console.log(`✓ concurrent edits: CLI tile (0,0) red, A tile (1,1) blue (CLI stopped ${Date.now() - t0} ms)`);

  // 4. Both converge on red + blue.
  const end = Date.now() + 60000;
  let pc = null, pa = null;
  while (Date.now() < end) {
    pc = existsSync(cliPic) ? await probeBytes(a, readFileSync(cliPic)) : { error: "missing" };
    pa = await probeImg(a);
    if (merged(pc) && merged(pa)) break;
    await sleep(500);
  }
  if (!merged(pc)) throw new Error(`the CLI's pic.png didn't merge: ${JSON.stringify(pc)}`);
  if (!merged(pa)) throw new Error(`A's attachment didn't merge: ${JSON.stringify(pa)}`);
  console.log("✓ both the CLI's file and A's attachment show red (0,0) and blue (1,1)");
  if (SHOTS) {
    mkdirSync(SHOTS, { recursive: true });
    await a.locator(".drawer .attachment").first().screenshot({ path: join(SHOTS, "image-merge-attachment-A.png") });
    writeFileSync(join(SHOTS, "image-merge-cli-pic.png"), readFileSync(cliPic));
    console.log(`  screenshots in ${SHOTS}`);
  }

  // 5. A stale re-upload (A's old copy: no red) must not revert the merged red tile.
  await a.setInputFiles(".attach-input", { name: "pic.png", mimeType: "image/png", buffer: picture([[[1, 1], BLUE]]) });
  await sleep(3000);
  pc = await probeBytes(a, readFileSync(cliPic));
  pa = await probeImg(a);
  if (!merged(pc) || !merged(pa)) {
    throw new Error(`a stale re-upload reverted the merge: cli=${JSON.stringify(pc)} A=${JSON.stringify(pa)}`);
  }
  console.log("✓ a stale re-upload keeps the merged tile on both");

  // 6. An undecodable .png is kept on A, flagged as not synced, and never reaches the CLI.
  await a.setInputFiles(".attach-input", { name: "junk.png", mimeType: "image/png", buffer: Buffer.from("not a png") });
  await a.waitForSelector(".drawer .attach-note >> text=/not synced/", { timeout: 10000 });
  await sleep(3000);
  if (existsSync(join(NDIR, "tickets", id, "attachments", "junk.png"))) throw new Error("an undecodable .png synced");
  console.log("✓ an undecodable .png is flagged 'not synced' and stays local");
  if (SHOTS) await a.locator(".drawer .attachments").screenshot({ path: join(SHOTS, "image-merge-attachments-A.png") });

  console.log("PASS: concurrent browser + CLI edits to a PNG attachment keep both tiles");
  code = 0;
} catch (e) {
  console.log("FAIL:", e.message);
  console.log("cli stdout (tail):", JSON.stringify(cliOut.slice(-1500)));
} finally {
  if (cli) {
    try { process.kill(cli.pid, "SIGCONT"); } catch {}
    cli.kill();
  }
  await browser.close();
}
process.exit(code);
