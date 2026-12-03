// The general-access dial in browsers and the CLI, over the real mesh:
//
//   Phase 1 — browser owner, browser link-holders:
//     A hosts, writes a card, claims the board and sets Share → General access
//     to "Anyone with the link — Viewer". B opens the link: it sees the board
//     read-only ("View only"), and even a write forced through the lib never
//     reaches A. B clicks "Ask to edit", A approves, and B's card reaches A. C
//     opens the link and reads. A switches to Restricted: the epoch rotates, B
//     (a member) keeps reading, C goes blind. A switches to Editor: C writes.
//
//   Phase 2 — browser owner, CLI link-holder:
//     A goes back to Viewer. A plain `riftpipe connect <link> <dir>` reads the
//     board; a card it writes never reaches A, and it says its edits stay local.
//
//   Phase 3 — CLI owner, browser link-holder:
//     `connect --accept --access viewer` hosts a pre-written card; browser D reads
//     it read-only. `riftpipe access <dir>` shows "viewer"; `riftpipe access <dir>
//     restricted` blinds D to new cards.
//
// SHOTS=<dir> also saves screenshots of the Share dialog and the auth bar in each mode.
// Run: see run-access-dial.sh (env PORT, WORK, BIN, SHOTS).
import { chromium } from "playwright";
import { openBoard, BOARD } from "./boards.mjs";
import { spawn, execFileSync } from "child_process";
import { readdirSync, existsSync, readFileSync, writeFileSync, mkdirSync } from "fs";
import { join } from "path";

const PORT = process.env.PORT || "8144";
const WORK = process.env.WORK;
const BIN = process.env.BIN || "./target/debug/riftpipe";
const SHOTS = process.env.SHOTS || "";
const base = `http://127.0.0.1:${PORT}/`;
const fail = (m) => { throw new Error(m); };
const wait = (ms) => new Promise((r) => setTimeout(r, ms));

async function hasCard(page, title) {
  return page.evaluate(
    (t) => Array.from(document.querySelectorAll(".card .title")).some((e) => e.textContent?.trim() === t),
    title,
  );
}
async function waitCard(page, title, ms = 8000) {
  const end = Date.now() + ms;
  while (Date.now() < end) { if (await hasCard(page, title)) return true; await wait(200); }
  return false;
}
async function addCard(page, title) {
  const input = page.locator(".add-card input").first();
  await input.fill(title);
  await input.press("Enter");
}
// The synced tree, not the UI (a Restricted non-member's board hides its cards).
const libHasCard = (page, title) =>
  page.evaluate(async (t) => {
    for (const id of await window.riftpipe.listDir("my-board/tickets")) {
      const md = await window.riftpipe.readFile(`my-board/tickets/${id}/card.md`);
      if (md !== null && md.split("\n")[0].replace(/^#\s*/, "").trim() === t) return true;
    }
    return false;
  }, title);
const authState = (page) => page.evaluate(() => window.riftpipe.authState());
async function waitState(page, pred, ms = 10000) {
  const end = Date.now() + ms;
  while (Date.now() < end) { const s = await authState(page); if (pred(s)) return s; await wait(250); }
  return null;
}

// The path of the card.md under `dir/my-board/tickets/*/` whose text contains `text`, or null.
function cardWithText(dir, text) {
  let ids;
  try { ids = readdirSync(join(dir, BOARD, "tickets")); } catch { return null; }
  for (const id of ids) {
    const p = join(dir, BOARD, "tickets", id, "card.md");
    try { if (existsSync(p) && readFileSync(p, "utf8").includes(text)) return p; } catch {}
  }
  return null;
}
async function waitCardFile(dir, text, ms) {
  const end = Date.now() + ms;
  while (Date.now() < end) { const p = cardWithText(dir, text); if (p) return p; await wait(250); }
  return null;
}

// A long-running `riftpipe connect …`, its stderr collected into `.err`.
function spawnCli(tag, args) {
  console.log(`spawning: riftpipe ${args.map((a) => (a.length > 60 ? a.slice(0, 40) + "…" : a)).join(" ")}`);
  const proc = spawn(BIN, args, { stdio: ["ignore", "pipe", "pipe"] });
  const cli = { proc, err: "" };
  proc.stdout.on("data", (d) => process.stdout.write(`[${tag}] ` + d));
  proc.stderr.on("data", (d) => { cli.err += d; process.stdout.write(`[${tag}!] ` + d); });
  proc.on("exit", (c) => console.log(`[${tag}] exited:`, c));
  return cli;
}
// A one-shot CLI call's stdout (throws on a non-zero exit).
const run = (args) => execFileSync(BIN, args, { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
async function poll(fn, ms, every = 500) {
  const end = Date.now() + ms;
  while (Date.now() < end) { const v = await fn(); if (v) return v; await wait(every); }
  return null;
}

async function shot(page, name) {
  if (!SHOTS) return;
  mkdirSync(SHOTS, { recursive: true });
  await page.screenshot({ path: join(SHOTS, `${name}.png`) });
  console.log(`  (screenshot ${name}.png)`);
}
// Open a link in a fresh browser profile and wait for the board (not for an editor:
// a view-only board has no add-card input).
async function joinView(browser, href, tag) {
  const p = await (await browser.newContext()).newPage();
  p.on("pageerror", (e) => console.log(`${tag} pageerror:`, e.message));
  await p.goto(href, { waitUntil: "load" });
  await p.waitForSelector(".columns", { timeout: 20000 });
  return p;
}
// Share → General access → `mode` → Done.
async function setDial(page, mode) {
  await page.locator(".share-btn").click();
  await page.locator(".access-select").selectOption(mode);
  await wait(300);
  await shot(page, `owner-share-${mode}`);
  await page.locator(".share-close").click();
}

const browser = await chromium.launch({ headless: true });
const clis = [];
let code = 1;
try {
  // ---------------- Phase 1: browser owner, browser link-holders ----------------
  console.log("== phase 1: browser owner, browser link-holders ==");
  const a = await (await browser.newContext()).newPage();
  a.on("pageerror", (e) => console.log("A pageerror:", e.message));
  await a.goto(base, { waitUntil: "load" });
  await openBoard(a, { timeout: 20000 });
  await a.waitForFunction(() => location.hash.length > 1, null, { timeout: 60000 });
  await addCard(a, "pre-viewer");
  await a.waitForSelector("text=pre-viewer", { timeout: 10000 });
  await a.locator(".share-btn").click();
  if (!(await a.locator(".access-select").isDisabled())) fail("an unclaimed board's dial should be disabled");
  await shot(a, "unclaimed-share");
  await a.locator(".share-close").click();
  await a.locator(".lock-btn").click();
  if (!(await waitState(a, (s) => s.isAuthor && s.epoch >= 1 && s.access === "restricted"))) fail("A should own a restricted board after Claim");
  const href = await a.evaluate(() => location.href);
  console.log("✓ A hosts, wrote pre-viewer and claimed (restricted)");

  await setDial(a, "viewer");
  if (!(await waitState(a, (s) => s.access === "viewer"))) fail("A's dial should be on viewer");
  await shot(a, "owner-bar-viewer");
  console.log("✓ A set General access → Anyone with the link — Viewer");

  const b = await joinView(browser, href, "B");
  await b.waitForSelector(".auth-status.view-only", { timeout: 40000 });
  if (!(await waitCard(b, "pre-viewer", 20000))) fail("a viewer-board link-holder should read the pre-existing card");
  if ((await b.locator(".add-card input").count()) !== 0) fail("a view-only board shows no add-card input");
  if ((await authState(b)).canWrite !== false) fail("a link-holder on a viewer board can't write");
  await shot(b, "viewer-link-holder");
  console.log("✓ B (link-holder) reads the board read-only");

  await b.evaluate(() => window.riftpipe.writeFile("my-board/tickets/tk_forged/card.md", "# forged\n"));
  await wait(5000);
  if ((await a.evaluate(() => window.riftpipe.readFile("my-board/tickets/tk_forged/card.md"))) !== null)
    fail("a view-only device's write (forced through the lib) reached the owner");
  console.log("✓ while B is view-only, a write forced through its lib doesn't reach A (it is held on B)");

  await b.locator(".ask-edit-btn").click();
  const bId = (await authState(b)).device;
  const bRow = a.locator(".req", { hasText: bId.slice(0, 8) });
  await bRow.waitFor({ timeout: 30000 });
  await bRow.locator(".approve-btn").click();
  await openBoard(b, { timeout: 30000 });
  await addCard(b, "b-edit");
  if (!(await waitCard(a, "b-edit", 30000))) fail("the approved member's card should reach A");
  if (!(await poll(async () => (await a.evaluate(() => window.riftpipe.readFile("my-board/tickets/tk_forged/card.md"))) !== null, 30000)))
    fail("approving B should publish the edit it held while view-only");
  console.log("✓ approving B published the edit it held while view-only (documented)");
  await b.locator(".share-btn").click();
  if (!(await b.locator(".access-select").isDisabled())) fail("a member can't change the dial");
  await shot(b, "member-share");
  await b.locator(".share-close").click();
  console.log("✓ B asked to edit, A approved, B's card reached A");

  const c = await joinView(browser, href, "C");
  await c.waitForSelector(".auth-status.view-only", { timeout: 40000 });
  if (!(await waitCard(c, "b-edit", 30000))) fail("C (link-holder) should read the member's card");
  console.log("✓ C (link-holder) reads the board");

  const e0 = (await authState(a)).epoch;
  await setDial(a, "restricted");
  if (!(await waitState(a, (s) => s.access === "restricted" && s.epoch > e0, 15000))) fail("restrict should rotate A's epoch");
  await addCard(a, "post-restrict");
  if (!(await waitCard(b, "post-restrict", 30000))) fail("member B should read after the switch to restricted");
  if (!(await waitState(c, (s) => s.access === "restricted" && !s.canRead, 30000))) fail("C should lose read on restricted");
  await wait(5000);
  if (await libHasCard(c, "post-restrict")) fail("C read a card written after the switch to restricted");
  await c.waitForSelector(".auth-status.no-access", { timeout: 10000 });
  await c.waitForSelector(".no-access-note", { timeout: 10000 });
  if ((await c.locator(".card").count()) !== 0) fail("a Restricted non-member's board should hide the cards it read earlier");
  if ((await c.locator(".add-card input").count()) !== 0) fail("a Restricted non-member gets no add-card input");
  await shot(c, "restricted-link-holder");
  await shot(a, "owner-bar-restricted");
  console.log("✓ Restricted: epoch rotated, B keeps reading, C is blind");

  await setDial(a, "editor");
  if (!(await waitState(c, (s) => s.access === "editor" && s.canWrite, 30000))) fail("C should be able to write on editor");
  await openBoard(c, { timeout: 30000 });
  await addCard(c, "c-editor");
  if (!(await waitCard(a, "c-editor", 30000))) fail("C's card should reach A on an editor board");
  await c.waitForSelector(".auth-status.link-editor", { timeout: 10000 });
  await shot(c, "editor-link-holder");
  await shot(a, "owner-bar-editor");
  console.log("✓ Editor: C (link-holder) writes");

  // ---------------- Phase 2: browser owner, CLI link-holder ----------------
  console.log("== phase 2: browser owner, CLI link-holder ==");
  await setDial(a, "viewer");
  if (!(await waitState(a, (s) => s.access === "viewer"))) fail("A's dial should be back on viewer");
  const L = join(WORK, "l");
  mkdirSync(L, { recursive: true });
  const lCli = spawnCli("cli-l", ["connect", href, L]);
  clis.push(lCli);
  if (!(await waitCardFile(L, "pre-viewer", 60000))) fail("a plain CLI link-holder should read the viewer board");
  console.log("✓ a plain CLI link-holder reads the browser's viewer board");
  mkdirSync(join(L, BOARD, "tickets", "tk_cliview"), { recursive: true });
  writeFileSync(join(L, BOARD, "tickets", "tk_cliview", "card.md"), "# from-cli-viewer\n");
  writeFileSync(join(L, BOARD, "tickets", "tk_cliview", "meta.toml"), 'column = "Todo"\nposition = 9\ndone = false\n');
  await wait(8000);
  if (await hasCard(a, "from-cli-viewer")) fail("a CLI link-holder's card reached the owner on a viewer board");
  if (!(await poll(() => lCli.err.includes("view-only for this device"), 10000))) fail("the CLI link-holder should warn its edits stay local");
  console.log("✓ the CLI link-holder's card stays local (and it says so)");
  lCli.proc.kill();

  // ---------------- Phase 3: CLI owner, browser link-holder ----------------
  console.log("== phase 3: CLI owner, browser link-holder ==");
  const F = join(WORK, "f3");
  mkdirSync(join(F, BOARD, "tickets", "tk_clifounder"), { recursive: true });
  writeFileSync(join(F, BOARD, "board.md"), "# My Board\n\n- Todo\n- Doing\n- Done\n");
  writeFileSync(join(F, BOARD, "tickets", "tk_clifounder", "card.md"), "# from-cli-founder\n");
  writeFileSync(join(F, BOARD, "tickets", "tk_clifounder", "meta.toml"), 'column = "Todo"\nposition = 0\ndone = false\n');
  const founder = spawnCli("cli-f", ["connect", "--accept", F, "--access", "viewer"]);
  clis.push(founder);
  const ticket = await poll(() => { try { return readFileSync(`${F}.ticket`, "utf8").trim(); } catch { return null; } }, 30000, 300);
  if (!ticket) fail("the CLI founder never wrote its ticket");
  const d = await joinView(browser, base + "#" + ticket, "D");
  await d.waitForSelector(".auth-status.view-only", { timeout: 40000 });
  if (!(await waitCard(d, "from-cli-founder", 30000))) fail("D should read the CLI founder's card");
  await shot(d, "viewer-on-cli-board");
  console.log("✓ browser D reads the CLI founder's viewer board read-only");

  const shown = await poll(() => { try { return run(["access", F]).trim(); } catch { return null; } }, 10000);
  if (shown !== "viewer") fail(`riftpipe access should print viewer, got ${JSON.stringify(shown)}`);
  console.log(run(["access", F, "restricted"]).trim());
  if (!(await waitState(d, (s) => s.access === "restricted" && !s.canRead, 30000))) fail("D should lose read when the CLI owner restricts");
  mkdirSync(join(F, BOARD, "tickets", "tk_after"), { recursive: true });
  writeFileSync(join(F, BOARD, "tickets", "tk_after", "card.md"), "# cli-after-restrict\n");
  writeFileSync(join(F, BOARD, "tickets", "tk_after", "meta.toml"), 'column = "Todo"\nposition = 1\ndone = false\n');
  await wait(8000);
  if (await libHasCard(d, "cli-after-restrict")) fail("D read a card the CLI owner wrote after restricting");
  console.log("✓ `riftpipe access <dir> restricted` blinds the browser link-holder");

  console.log("\nPASS — access dial: viewer reads/can't write (UI and lib), ask-to-edit, restrict rotates and blinds, editor opens; CLI↔browser both ways");
  code = 0;
} catch (e) {
  console.log("FAIL:", e.message);
} finally {
  for (const c of clis) c.proc.kill();
  await browser.close();
}
process.exit(code);
