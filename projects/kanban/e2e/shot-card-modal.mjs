// Card pop-up evidence for the UX loops (plan-card-view Phase D): seeds a long card (every markdown
// block, tags, an attached image, 4 comments) and an empty one, then per viewport shoots the open
// modal, scroll tiles, Edit mode, the Sketch toolbar, the empty card and the image, runs axe on the
// dialog, and lists small targets and horizontal overflow; at desktop it walks the dialog by keyboard.
// Run against a `vite preview` of the built app (run-shot-card-modal.sh does this):
//   PORT=8172 OUT=/tmp/riftpipe-ux/card-modal/baseline [THEME=<id>] [SCENES=card,board]
//   [VIEWPORTS=desktop,mobile] [COLOR_SCHEME=dark] node shot-card-modal.mjs
// SCENES with "board" also shoots the board and runs axe on it (axe-board-<vp>.json); VIEWPORTS
// picks a subset of desktop/tablet/mobile; COLOR_SCHEME emulates prefers-color-scheme.
import { mkdirSync, writeFileSync } from "node:fs";
import { deflateSync } from "node:zlib";
import { chromium } from "playwright";
import AxeBuilder from "@axe-core/playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8172";
const base = `http://127.0.0.1:${PORT}/`;
const OUT = process.env.OUT || "/tmp/riftpipe-ux/card-modal/baseline";
const THEME = process.env.THEME || "";
const SCENES = new Set((process.env.SCENES || "card").split(",").map((s) => s.trim()).filter(Boolean));
const TIMEOUT = 20000;
const AXE_TAGS = ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa", "wcag22aa"];
const ALL_VIEWPORTS = [
  { name: "desktop", width: 1440, height: 900 },
  { name: "tablet", width: 768, height: 1024 },
  { name: "mobile", width: 390, height: 844 },
];
const VIEWPORT_NAMES = (process.env.VIEWPORTS || "").split(",").map((s) => s.trim()).filter(Boolean);
const VIEWPORTS = VIEWPORT_NAMES.length ? ALL_VIEWPORTS.filter((v) => VIEWPORT_NAMES.includes(v.name)) : ALL_VIEWPORTS;
const COLOR_SCHEME = process.env.COLOR_SCHEME || "light";
const LONG_ID = "tk_ux000001";
const EMPTY_ID = "tk_ux000002";
const LONG_TITLE = "Card pop-up review fixture: a long card with every markdown block";
const EMPTY_TITLE = "An empty card";
mkdirSync(OUT, { recursive: true });

// ---- a 128×128 PNG (the encoder from card-images.mjs) ----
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

// ---- the fixture text ----
const LONG_LINE = "const columns = board.columns.filter((c) => c.cards.length > 0).map((c) => ({ name: c.name, count: c.cards.length }));";
const LONG_URL = "https://example.invalid/" + "a1b2c3d4e5".repeat(18) + "/end";
const DESCRIPTION = [
  "# What this card covers",
  "The card pop-up should read like a document: headings, paragraphs, lists, tables, quotes, code and images, all inside one scrolling dialog.",
  "## Background",
  "A board member opens a card to read it, then edits the description, adds a comment or attaches a file. This fixture holds one of every block the renderer knows, so a review sees them all at once.",
  "Paragraph three is plain prose with **bold**, _emphasis_, ~~struck~~ text and `inline code`, and a [regular link](https://example.invalid/page).",
  "### Details",
  "Paragraph four runs long on purpose. It keeps going so that the line length of body text in the main column can be measured at each viewport, and so that wrapping, spacing and the rhythm between paragraphs and headings are visible in the screenshots.",
  "Paragraph five is short.",
  "Paragraph six sits before the list.",
  "- the first item\n- the second item, a little longer than the first\n- the third item with `code`",
  "| Column | Cards | Owner |\n| --- | --- | --- |\n| Todo | 4 | ana |\n| Doing | 2 | ben |\n| Done | 11 | cy |",
  "> A quoted note from a comment elsewhere: keep the description the single source of truth.",
  "```rust\nfn main() {\n    let total: u32 = (1..=10).sum();\n    println!(\"total = {total}\");\n}\n```",
  "```ts\n" + LONG_LINE + "\nexport const n = 42; // the answer\n```",
  `A 200-character unbroken URL: ${LONG_URL}`,
  "Paragraph seven comes after the code and the URL, the last prose before the images.",
  "![pic](attachments/pic.png)",
  "![remote diagram](https://example.invalid/diagram.png)",
].join("\n\n");
const COMMENTS = [
  "Looks good to me.",
  "Repro with `riftboard show` then:\n\n```sh\nriftboard edit main tk_1 --append \"note\"\n```",
  ("This comment is long on purpose, to check how a wall of text reads inside the comment list. ".repeat(7)).trim().slice(0, 600),
  "Last one: **done** for now.",
];

// ---- page-side helpers ----
/** Focusable elements in the dialog under 24×24 CSS px. `exempt` names the SC 2.5.8 exception that
 *  applies: "inline" (a link in a sentence) or "spacing" (a 24px circle on its centre touches no
 *  other target or undersized target's circle; the ux-check method); null = fails 2.5.8. */
const smallTargets = () => {
  const dlg = document.querySelector("dialog.card-modal");
  if (!dlg) return [];
  const q = 'a[href], button, input:not([type="hidden"]), select, textarea, summary, [role="button"], [tabindex]:not([tabindex="-1"])';
  const sel = (el) => el.localName + (el.className && typeof el.className === "string" ? "." + el.className.trim().split(/\s+/).join(".") : "");
  const all = [...dlg.querySelectorAll(q)].map((el) => ({ el, r: el.getBoundingClientRect() })).filter(({ r }) => r.width > 0 || r.height > 0);
  const small = (t) => t.r.width < 24 || t.r.height < 24;
  return all.filter(small).map((a) => {
    const p = a.el.parentElement;
    const inline = getComputedStyle(a.el).display === "inline" && !!p &&
      [...p.childNodes].some((n) => n.nodeType === 3 && n.textContent.trim().length > 1);
    const cx = a.r.left + a.r.width / 2, cy = a.r.top + a.r.height / 2;
    const collides = all.some((b) => {
      if (b === a || b.el.contains(a.el) || a.el.contains(b.el)) return false;
      if (small(b) && Math.hypot(cx - (b.r.left + b.r.width / 2), cy - (b.r.top + b.r.height / 2)) < 24) return true;
      const dx = Math.max(b.r.left - cx, 0, cx - b.r.right), dy = Math.max(b.r.top - cy, 0, cy - b.r.bottom);
      return Math.hypot(dx, dy) < 12;
    });
    return { selector: sel(a.el), text: (a.el.textContent || a.el.getAttribute("placeholder") || a.el.getAttribute("type") || "").trim().slice(0, 40),
      size: `${Math.round(a.r.width)}x${Math.round(a.r.height)}`, exempt: inline ? "inline" : collides ? null : "spacing" };
  });
};
/** Horizontal overflow inside the dialog: the dialog's own scroll width, elements past its edges
 *  that no inner scroller clips, and inner horizontal scrollers (pre, tables) that do scroll. */
const dialogOverflow = () => {
  const dlg = document.querySelector("dialog.card-modal");
  if (!dlg) return null;
  const sel = (el) => el.localName + (el.className && typeof el.className === "string" ? "." + el.className.trim().split(/\s+/).join(".") : "");
  const box = dlg.getBoundingClientRect();
  const clipped = (el) => {
    for (let a = el.parentElement; a && a !== dlg; a = a.parentElement) {
      if (["auto", "scroll", "hidden", "clip"].includes(getComputedStyle(a).overflowX)) return true;
    }
    return false;
  };
  const offenders = [];
  const scrollers = [];
  for (const el of dlg.querySelectorAll("*")) {
    const r = el.getBoundingClientRect();
    if (r.width === 0) continue;
    if ((r.right > box.right + 1 || r.left < box.left - 1) && !clipped(el)) offenders.push(el);
    if (el.scrollWidth > el.clientWidth + 1 && ["auto", "scroll"].includes(getComputedStyle(el).overflowX)) {
      scrollers.push({ selector: sel(el), clientWidth: el.clientWidth, scrollWidth: el.scrollWidth });
    }
  }
  // Report the innermost culprits, not every ancestor they push out.
  const set = new Set(offenders);
  const culprits = offenders.filter((el) => ![...el.children].some((c) => set.has(c))).map((el) => {
    const r = el.getBoundingClientRect();
    return { selector: sel(el), left: Math.round(r.left - box.left), right: Math.round(r.right - box.left), width: Math.round(r.width) };
  });
  return { dialogWidth: Math.round(box.width), dialogScrollWidth: dlg.scrollWidth, dialogClientWidth: dlg.clientWidth,
    offenders: culprits.slice(0, 15), innerScrollers: scrollers.slice(0, 10) };
};
/** Where things sit in the open long card (for the sketch, editor and title findings). */
const dialogLayout = () => {
  const dlg = document.querySelector("dialog.card-modal");
  const top = (el) => (el ? Math.round(el.getBoundingClientRect().top - dlg.getBoundingClientRect().top + dlg.scrollTop) : null);
  const comments = [...dlg.querySelectorAll(".detail-label")].find((e) => e.textContent.trim() === "Comments");
  const canvas = dlg.querySelector(".sketch-canvas")?.getBoundingClientRect();
  const title = dlg.querySelector(".detail-title");
  const close = dlg.querySelector(".drawer-close");
  return {
    dialogHeight: dlg.clientHeight, scrollHeight: dlg.scrollHeight,
    descriptionHeight: Math.round(dlg.querySelector(".detail-description-view")?.getBoundingClientRect().height ?? 0),
    commentsTop: top(comments),
    sketchCanvas: canvas ? `${Math.round(canvas.width)}x${Math.round(canvas.height)}` : "none",
    titleWidth: title.clientWidth, titleScrollWidth: title.scrollWidth, titleClipped: title.scrollWidth > title.clientWidth + 1,
    closeSticky: (() => {
      for (let e = close; e && e !== dlg; e = e.parentElement) if (["sticky", "fixed"].includes(getComputedStyle(e).position)) return true;
      return false;
    })(),
  };
};
const describeFocus = () => {
  const el = document.activeElement;
  if (!el || el === document.body || el === document.documentElement) return { tag: "body", inDialog: false };
  const r = el.getBoundingClientRect();
  return {
    tag: el.localName,
    class: typeof el.className === "string" ? el.className : "",
    text: (el.textContent || el.getAttribute("aria-label") || el.getAttribute("placeholder") || el.getAttribute("type") || "").trim().replace(/\s+/g, " ").slice(0, 50),
    inDialog: !!el.closest("dialog.card-modal"),
    rect: { x: Math.round(r.left), y: Math.round(r.top), w: Math.round(r.width), h: Math.round(r.height) },
  };
};

// ---- the run ----
const browser = await chromium.launch({ headless: true });
const consoleErrors = [];
let phase = "seed"; // where the run is, for console errors
try {
  const ctx = await browser.newContext({ viewport: { width: VIEWPORTS[0].width, height: VIEWPORTS[0].height }, colorScheme: COLOR_SCHEME });
  if (THEME) await ctx.addInitScript((t) => localStorage.setItem("riftpipe-kanban-theme", t), THEME);
  const p = await ctx.newPage();
  p.on("dialog", (d) => void d.accept());
  p.on("console", (m) => { if (m.type() === "error") consoleErrors.push(`[${phase}] ${m.text()}`); });
  p.on("pageerror", (e) => consoleErrors.push(`[${phase}] pageerror: ${e.message}`));

  const modal = () => p.locator("dialog.card-modal[open]");
  const openCard = async (title) => {
    await p.locator(".card .title-link", { hasText: title }).click();
    await p.waitForFunction((t) => document.querySelector("dialog.card-modal[open] .detail-title")?.value === t, title, { timeout: TIMEOUT });
  };
  const closeCard = async () => {
    await p.keyboard.press("Escape");
    await p.waitForSelector("dialog.card-modal", { state: "detached", timeout: TIMEOUT });
  };
  const scrollDialog = (top) => p.evaluate((t) => { const d = document.querySelector("dialog.card-modal"); d.scrollTop = t; return d.scrollTop; }, top);
  const settle = () => p.waitForTimeout(250);

  // 1 seed
  await p.goto(base, { waitUntil: "load" });
  await openBoard(p);
  await p.evaluate(async ({ longId, emptyId, longTitle, emptyTitle, description }) => {
    await window.riftpipe.writeFile(`tickets/${longId}/row.toml`, 'column = "Todo"\ndone = false\nposition = 1\ntag-bug = true\ntag-ui = true\ntag-ungroomed = true\n');
    await window.riftpipe.writeFile(`tickets/${longId}/card.md`, `# ${longTitle}\n\n${description}\n`);
    await window.riftpipe.writeFile(`tickets/${emptyId}/row.toml`, 'column = "Todo"\ndone = false\nposition = 2\n');
    await window.riftpipe.writeFile(`tickets/${emptyId}/card.md`, `# ${emptyTitle}\n`);
  }, { longId: LONG_ID, emptyId: EMPTY_ID, longTitle: LONG_TITLE, emptyTitle: EMPTY_TITLE, description: DESCRIPTION });
  await p.locator(".card .title-link", { hasText: LONG_TITLE }).waitFor({ timeout: TIMEOUT });
  await openCard(LONG_TITLE);
  await p.setInputFiles(".attach-input", {
    name: "pic.png", mimeType: "image/png",
    buffer: picture([[[0, 0], [0, 82, 204]], [[1, 1], [222, 53, 11]]]),
  });
  await p.waitForSelector(".attachment-name >> text=pic.png", { timeout: TIMEOUT });
  for (const [i, text] of COMMENTS.entries()) {
    await p.locator(".add-comment textarea").fill(text);
    await p.locator(".add-comment button[type=submit]").click();
    await p.waitForFunction((n) => document.querySelectorAll(".comment").length >= n, i + 1, { timeout: TIMEOUT });
  }
  await p.waitForFunction(() => {
    const i = document.querySelector('.detail-description-view img.md-img[data-attachment="pic.png"]');
    return i && i.complete && i.naturalWidth === 128;
  }, null, { timeout: TIMEOUT });
  await p.locator(".detail-description-view pre.md-code code.hljs").first().waitFor({ timeout: TIMEOUT });
  await closeCard();

  const summary = [];
  const boardSummary = [];
  /** axe over the whole page (no dialog open) into axe-<scene>-<vp>.json. */
  const boardAxe = async (scene, vp) => {
    const res = await new AxeBuilder({ page: p }).withTags(AXE_TAGS).analyze();
    const violations = res.violations.map((v) => ({
      id: v.id, impact: v.impact, help: v.help, tags: v.tags.filter((t) => t.startsWith("wcag")),
      nodes: v.nodes.map((n) => ({ target: n.target.join(" "), summary: n.failureSummary })),
    }));
    writeFileSync(`${OUT}/axe-${scene}-${vp.name}.json`, JSON.stringify({ viewport: vp, violations }, null, 2));
    const pageOverflow = await p.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth);
    boardSummary.push({ scene, vp, violations, pageOverflow });
  };
  for (const vp of VIEWPORTS) {
    await p.setViewportSize({ width: vp.width, height: vp.height });
    await settle();
    if (SCENES.has("board")) {
      await p.screenshot({ path: `${OUT}/board-${vp.name}.png` });
      await p.screenshot({ path: `${OUT}/board-${vp.name}-full.png`, fullPage: true });
      await boardAxe("board", vp);
    }
    if (!SCENES.has("card")) continue;

    phase = `${vp.name} empty card`;
    // the empty card (first, so the previous viewport's Edit → Done → close is the step just before it)
    await openCard(EMPTY_TITLE);
    await settle();
    await p.screenshot({ path: `${OUT}/${vp.name}-empty.png` });
    const empty = {
      emptyStateShown: (await p.locator(".detail-description-empty").count()) === 1,
      cardMd: await p.evaluate((id) => window.riftpipe.readFile(`tickets/${id}/card.md`), EMPTY_ID),
    };
    await closeCard();

    phase = `${vp.name} long card`;
    // open + scroll tiles
    await openCard(LONG_TITLE);
    await p.waitForFunction(() => {
      const i = document.querySelector('.detail-description-view img.md-img[data-attachment="pic.png"]');
      return i && i.complete && i.naturalWidth === 128 && document.querySelector(".detail-description-view code.hljs");
    }, null, { timeout: TIMEOUT });
    await settle();
    await p.screenshot({ path: `${OUT}/${vp.name}-open.png` });
    const { clientHeight, scrollHeight } = await p.evaluate(() => {
      const d = document.querySelector("dialog.card-modal");
      return { clientHeight: d.clientHeight, scrollHeight: d.scrollHeight };
    });
    let tiles = 0;
    for (let top = clientHeight; top < scrollHeight; top += clientHeight) {
      await scrollDialog(top);
      await settle();
      tiles++;
      await p.screenshot({ path: `${OUT}/${vp.name}-tile-${tiles}.png` });
    }
    await scrollDialog(0);
    await settle();

    // axe, targets, overflow (on the open long card, scrolled to the top)
    const axe = await new AxeBuilder({ page: p }).include("dialog.card-modal").withTags(AXE_TAGS).analyze();
    const violations = axe.violations.map((v) => ({
      id: v.id, impact: v.impact, help: v.help, helpUrl: v.helpUrl, tags: v.tags.filter((t) => t.startsWith("wcag")),
      nodes: v.nodes.map((n) => ({ target: n.target.join(" "), summary: n.failureSummary })),
    }));
    writeFileSync(`${OUT}/axe-${vp.name}.json`, JSON.stringify({ viewport: vp, violations, incomplete: axe.incomplete.map((v) => ({ id: v.id, impact: v.impact, nodes: v.nodes.length })) }, null, 2));
    const targets = await p.evaluate(smallTargets);
    writeFileSync(`${OUT}/targets-${vp.name}.json`, JSON.stringify({ viewport: vp, targets }, null, 2));
    const overflow = await p.evaluate(dialogOverflow);
    writeFileSync(`${OUT}/overflow-${vp.name}.json`, JSON.stringify({ viewport: vp, overflow }, null, 2));
    const layout = await p.evaluate(dialogLayout);

    // the image in view
    await p.locator('.detail-description-view img.md-img[data-attachment="pic.png"]').evaluate((el) => el.scrollIntoView({ block: "center" }));
    await settle();
    await p.screenshot({ path: `${OUT}/${vp.name}-images.png` });

    phase = `${vp.name} Edit, Done, Sketch, close`;
    // Edit mode
    await scrollDialog(0);
    await p.locator(".detail-edit").click();
    await p.locator(".detail-description").waitFor({ timeout: TIMEOUT });
    await settle();
    await p.screenshot({ path: `${OUT}/${vp.name}-edit.png` });
    await p.locator(".detail-edit-done").click();
    await p.locator(".detail-description-view").waitFor({ timeout: TIMEOUT });
    // the Sketch toolbar (its buttons share the card's secondary button look)
    await p.locator(".sketch-toggle").click();
    await p.locator(".sketch-toolbar").evaluate((el) => el.scrollIntoView({ block: "center" }));
    await settle();
    await p.screenshot({ path: `${OUT}/${vp.name}-sketch.png` });
    await closeCard();

    summary.push({ vp, tiles, violations, targets, overflow, layout, empty });
  }

  // keyboard pass (desktop): the board title → Enter → Tab ×40 → Esc
  let keyboard = null;
  if (SCENES.has("card")) {
    phase = "keyboard";
    const vp = VIEWPORTS[0];
    await p.setViewportSize({ width: vp.width, height: vp.height });
    await settle();
    await p.locator(".card .title-link", { hasText: LONG_TITLE }).focus();
    await p.keyboard.press("Enter");
    await modal().waitFor({ timeout: TIMEOUT });
    await settle();
    const steps = [{ n: 0, key: "Enter", ...(await p.evaluate(describeFocus)) }];
    await p.screenshot({ path: `${OUT}/kbd-00.png` });
    for (let i = 1; i <= 40; i++) {
      await p.keyboard.press("Tab");
      await p.waitForTimeout(150);
      const f = await p.evaluate(describeFocus);
      const nn = String(i).padStart(2, "0");
      await p.screenshot({ path: `${OUT}/kbd-${nn}.png` });
      // Visible focus = focusing changes pixels around the element (the ux-check method).
      if (f.rect && f.rect.w > 0 && f.rect.h > 0) {
        const x = Math.max(0, f.rect.x - 8), y = Math.max(0, f.rect.y - 8);
        const clip = { x, y, width: Math.min(vp.width, f.rect.x + f.rect.w + 8) - x, height: Math.min(vp.height, f.rect.y + f.rect.h + 8) - y };
        if (clip.width >= 2 && clip.height >= 2) {
          const h = await p.evaluateHandle(() => document.activeElement);
          const focused = await p.screenshot({ clip, animations: "disabled" });
          await h.evaluate((el) => el.blur());
          await p.waitForTimeout(120);
          const blurred = await p.screenshot({ clip, animations: "disabled" });
          await h.evaluate((el) => el.focus({ preventScroll: true }));
          await p.waitForTimeout(60);
          f.visibleFocus = !focused.equals(blurred);
        } else f.visibleFocus = null; // off screen
      } else f.visibleFocus = null;
      steps.push({ n: i, key: "Tab", ...f });
    }
    await p.keyboard.press("Escape");
    await p.waitForSelector("dialog.card-modal", { state: "detached", timeout: TIMEOUT });
    await p.waitForTimeout(150);
    const afterEsc = await p.evaluate(describeFocus);
    const focusReturnedToCard = await p.evaluate((t) => document.activeElement?.matches(".card .title-link") && document.activeElement.textContent.trim() === t, LONG_TITLE);
    await p.screenshot({ path: `${OUT}/kbd-esc.png` });
    keyboard = { steps, afterEsc, focusReturnedToCard };
    writeFileSync(`${OUT}/keyboard.json`, JSON.stringify(keyboard, null, 2));
  }

  // the All view (board scene): a second board, so cards and the filter carry project chips, and
  // the Activity panel colours each event's board name
  if (SCENES.has("board")) {
    phase = "all boards";
    await p.locator(".new-board").click();
    await p.locator(".new-board-dialog input[name=board-name]").fill("Beta");
    await p.locator(".new-board-dialog button[type=submit]").click();
    await p.waitForURL(/[?&]b=beta/, { timeout: TIMEOUT });
    await p.waitForSelector(".new-board-dialog", { state: "detached", timeout: TIMEOUT });
    const add = p.locator(".column", { has: p.locator(".column-title", { hasText: "Doing" }) }).locator(".add-card input");
    await add.fill("A card on the Beta board");
    await add.press("Enter");
    await p.locator(".card .title", { hasText: "A card on the Beta board" }).waitFor({ timeout: TIMEOUT });
    await p.selectOption(".board-select", "all");
    await p.waitForURL(/[?&]view=all/, { timeout: TIMEOUT });
    await p.locator(".card .project-tag").first().waitFor({ timeout: TIMEOUT });
    for (const vp of VIEWPORTS) {
      await p.setViewportSize({ width: vp.width, height: vp.height });
      await settle();
      await p.screenshot({ path: `${OUT}/board-all-${vp.name}.png` });
      await boardAxe("board-all", vp);
    }
    const vp = VIEWPORTS[0];
    await p.setViewportSize({ width: vp.width, height: vp.height });
    await p.locator(".activity-toggle").click();
    await p.locator(".activity .event-project").first().waitFor({ timeout: TIMEOUT });
    await settle();
    await p.screenshot({ path: `${OUT}/board-all-activity-${vp.name}.png` });
    await boardAxe("board-all-activity", vp);
  }

  // summary.md
  const L = [`# card-modal shots: ${new Date().toISOString()}`, "", `- base: ${base} · theme: ${THEME || "(default)"} · colour scheme: ${COLOR_SCHEME} · scenes: ${[...SCENES].join(",")}`, ""];
  const impacts = (vs) => ["critical", "serious", "moderate", "minor"].map((k) => {
    const of = vs.filter((v) => v.impact === k);
    return `${of.length}(${of.reduce((n, v) => n + v.nodes.length, 0)})`;
  }).join(" / ");
  if (boardSummary.length) {
    L.push("## board axe", "", "| scene | viewport | axe critical/serious/moderate/minor (nodes) | page h-overflow |", "| --- | --- | --- | --- |");
    for (const b of boardSummary) L.push(`| ${b.scene} | ${b.vp.name} ${b.vp.width}×${b.vp.height} | ${impacts(b.violations)} | ${b.pageOverflow}px |`);
    L.push("");
    for (const b of boardSummary) for (const v of b.violations) L.push(`- ${b.scene} ${b.vp.name}: **${v.impact}** \`${v.id}\` (${v.nodes.length} nodes): ${v.help}. e.g. \`${v.nodes[0]?.target}\``);
    L.push("");
  }
  if (summary.length) {
    L.push("| viewport | tiles | axe critical/serious/moderate/minor (nodes) | targets <24px (failing 2.5.8) | h-overflow in dialog | inner h-scrollers |", "| --- | --- | --- | --- | --- | --- |");
    for (const s of summary) {
      const imp = (k) => {
        const vs = s.violations.filter((v) => v.impact === k);
        return `${vs.length}(${vs.reduce((n, v) => n + v.nodes.length, 0)})`;
      };
      const ov = s.overflow;
      const hOver = ov ? `${ov.dialogScrollWidth - ov.dialogClientWidth}px, ${ov.offenders.length} elements` : "n/a";
      L.push(`| ${s.vp.name} ${s.vp.width}×${s.vp.height} | ${s.tiles} | ${["critical", "serious", "moderate", "minor"].map(imp).join(" / ")} | ${s.targets.length} (${s.targets.filter((t) => !t.exempt).length}) | ${hOver} | ${ov ? ov.innerScrollers.length : 0} |`);
    }
    L.push("", "## axe violations");
    const seen = new Map();
    for (const s of summary) for (const v of s.violations) {
      const e = seen.get(v.id) ?? { v, vps: [], max: 0 };
      e.vps.push(s.vp.name);
      e.max = Math.max(e.max, v.nodes.length);
      seen.set(v.id, e);
    }
    if (!seen.size) L.push("- none");
    for (const { v, vps, max } of seen.values()) L.push(`- **${v.impact}** \`${v.id}\` ${v.tags.join(" ")} (${vps.join(", ")}; up to ${max} nodes): ${v.help}. e.g. \`${v.nodes[0]?.target}\``);
    L.push("", "## small targets (desktop)");
    const t0 = summary[0].targets;
    if (!t0.length) L.push("- none");
    for (const t of t0) L.push(`- \`${t.selector}\` "${t.text}" ${t.size}${t.exempt ? ` (exempt: ${t.exempt})` : " (fails 2.5.8)"}`);
    L.push("", "## layout (long card; px from the dialog's top)");
    for (const s of summary) {
      const l = s.layout;
      L.push(`- ${s.vp.name}: dialog ${l.dialogHeight} tall, content ${l.scrollHeight}; description view ${l.descriptionHeight} tall; Comments heading at ${l.commentsTop}; sketch canvas ${l.sketchCanvas}; title ${l.titleClipped ? `clipped (${l.titleScrollWidth} px of text in ${l.titleWidth})` : "fits"}; close button ${l.closeSticky ? "stays in view" : "scrolls away"}`);
    }
    L.push("", "## the empty card");
    for (const s of summary) L.push(`- ${s.vp.name}: empty state shown: ${s.empty.emptyStateShown}; its card.md is ${s.empty.cardMd?.length ?? 0} bytes${s.empty.emptyStateShown ? "" : ` (starts ${JSON.stringify((s.empty.cardMd ?? "").slice(0, 60))})`}`);
    L.push("", "## horizontal overflow");
    for (const s of summary) {
      const ov = s.overflow;
      L.push(`- ${s.vp.name}: dialog scrollWidth ${ov.dialogScrollWidth} / clientWidth ${ov.dialogClientWidth}; offenders: ${ov.offenders.map((o) => `\`${o.selector}\` (${o.left}..${o.right})`).join(", ") || "none"}; inner scrollers: ${ov.innerScrollers.map((o) => `\`${o.selector}\` ${o.clientWidth}/${o.scrollWidth}`).join(", ") || "none"}`);
    }
  }
  if (keyboard) {
    const tabs = keyboard.steps.filter((s) => s.key === "Tab");
    const noFocus = tabs.filter((s) => s.visibleFocus === false);
    const outside = tabs.filter((s) => !s.inDialog && s.tag !== "body");
    L.push("", "## keyboard (desktop)",
      `- after Enter on the board title: \`${keyboard.steps[0].tag}.${keyboard.steps[0].class}\` (in dialog: ${keyboard.steps[0].inDialog})`,
      `- Tab ×${tabs.length}: ${noFocus.length} steps without a visible focus, ${outside.length} outside the dialog, ${tabs.filter((s) => s.tag === "body").length} on the page body/browser chrome`,
      `- Esc: focus lands on \`${keyboard.afterEsc.tag}.${keyboard.afterEsc.class ?? ""}\` "${keyboard.afterEsc.text ?? ""}" (back on the card: ${keyboard.focusReturnedToCard})`);
    for (const s of noFocus) L.push(`  - no visible focus: step ${s.n} \`${s.tag}.${s.class}\` "${s.text}" (kbd-${String(s.n).padStart(2, "0")}.png)`);
  }
  L.push("", `## console errors: ${consoleErrors.length}`);
  for (const e of consoleErrors.slice(0, 10)) L.push(`- ${e.slice(0, 200)}`);
  writeFileSync(`${OUT}/summary.md`, L.join("\n") + "\n");
  console.log(`wrote ${OUT}/summary.md`);
  console.log("OK shot-card-modal");
} catch (err) {
  console.error(`FAIL shot-card-modal: ${err instanceof Error ? err.stack : String(err)}`);
  process.exitCode = 1;
} finally {
  await browser.close();
}
