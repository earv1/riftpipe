// Archive vs a late edit over the REAL iroh mesh: browser A (host) and the CLI C
// (`riftpipe connect <href> <dir>`).
//   1. The CLI holds the Done card.
//   2. The CLI goes offline; on disk, it edits the card's card.md and adds a comment.
//   3. A archives the card (the CLI is still offline).
//   4. The CLI comes back: the late edit and comment win over the archive (edit beats delete),
//      so the card returns to A — but into the archive, with the late title, text and comment.
//   5. Reopening it brings the late edit back to Todo, on both A and the CLI.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";
import { spawn } from "child_process";
import { readdirSync, existsSync, readFileSync, mkdirSync, writeFileSync } from "fs";
import { join } from "path";
import { setTimeout as sleep } from "timers/promises";

const PORT = process.env.PORT || "8180";
const NDIR = process.env.NDIR;
const BIN = process.env.BIN || "./target/debug/riftpipe";
const base = `http://127.0.0.1:${PORT}/`;
const rnd = Math.random().toString(16).slice(2, 7);

const dialogs = [];
function wirePage(pg, tag) {
  pg.on("dialog", (d) => { dialogs.push(`${tag}:${d.type()}:${d.message()}`); d.accept(); });
  pg.on("pageerror", (e) => console.log(`[${tag}] pageerror:`, e.message));
  pg.on("console", (m) => { if (m.type() === "error") console.log(`[${tag}] console:`, m.text()); });
  return pg;
}
async function addCard(pg, title) {
  const inp = pg.locator(".add-card input").first();
  await inp.fill(title);
  await inp.press("Enter");
  await pg.waitForSelector(`.card .title >> text=${title}`, { timeout: 10000 });
}
const waitCard = (pg, title, ms = 60000) =>
  pg.waitForSelector(`.card .title >> text=${title}`, { timeout: ms });
/** Wait until no card on `pg` is titled `title`. */
const waitGone = (pg, title, ms = 60000) =>
  pg.waitForFunction(
    (t) => !Array.from(document.querySelectorAll(".card .title")).some((e) => e.textContent?.trim() === t),
    title,
    { timeout: ms, polling: 200 },
  );
const hasCard = (pg, title) =>
  pg.evaluate((t) => Array.from(document.querySelectorAll(".card .title")).some((e) => e.textContent?.trim() === t), title);
/** Poll `fn` every 200 ms until it is truthy; throw `what` after `ms`. */
async function waitPath(fn, what, ms = 60000) {
  const end = Date.now() + ms;
  while (Date.now() < end) { if (fn()) return; await sleep(200); }
  throw new Error(what);
}
/** The CLI-side card id whose card.md is titled `title`, or null. */
function cardIdByTitle(title) {
  try {
    for (const t of readdirSync(join(NDIR, "tickets"))) {
      const p = join(NDIR, "tickets", t, "card.md");
      if (existsSync(p) && readFileSync(p, "utf8").split("\n").some((l) => l.trim() === `# ${title}`)) return t;
    }
  } catch {}
  return null;
}

const LATE = `late-${rnd}`;
const EDITED = `${LATE} edited`;
const LINE = `late line ${rnd}`;
const COMMENT_FILE = "2026-12-09T00-00-00.000Z__cli.md";

let cli = null;
let cliOut = "";
function startCli(href) {
  cli = spawn(BIN, ["connect", href, NDIR], { stdio: ["ignore", "pipe", "pipe"] });
  cli.stdout.on("data", (d) => { cliOut += d; process.stdout.write("[cli] " + d); });
  cli.stderr.on("data", (d) => process.stdout.write("[cli!] " + d));
}
async function stopCli() {
  if (!cli) return;
  const exited = new Promise((r) => cli.on("exit", r));
  cli.kill();
  await exited;
  cli = null;
}

const browser = await chromium.launch();
let code = 1;
try {
  const ctxA = await browser.newContext();
  const a = wirePage(await ctxA.newPage(), "A");
  await a.goto(base, { waitUntil: "load" });
  await openBoard(a, { timeout: 20000 });
  await a.waitForFunction(() => !!globalThis.riftpipe?.boardLink?.(), null, { timeout: 60000 });
  const href = await a.evaluate(() => globalThis.riftpipe.shareLink());
  const ticket = await a.evaluate(() => globalThis.riftpipe.boardLink());
  console.log(`A hosting (${ticket.length}-char ticket)`);

  startCli(href);
  await sleep(5000);

  await addCard(a, LATE);
  await a.locator(".card", { hasText: LATE }).dragTo(a.locator(".column", { has: a.locator(".column-title", { hasText: "Done" }) }));
  let id = null;
  await waitPath(() => (id = cardIdByTitle(LATE)) && (() => {
    try { return readFileSync(join(NDIR, "tickets", id, "row.toml"), "utf8").includes('column = "Done"'); }
    catch { return false; }
  })(), "the CLI never got the Done card");
  console.log("✓ the CLI holds the Done card");

  await stopCli();
  await sleep(1000);
  writeFileSync(join(NDIR, "tickets", id, "card.md"), `# ${EDITED}\n\n${LINE}\n`);
  mkdirSync(join(NDIR, "tickets", id, "comments"), { recursive: true });
  writeFileSync(join(NDIR, "tickets", id, "comments", COMMENT_FILE), `late comment ${rnd}`);
  console.log("CLI offline; edited the card and commented");

  await a.locator(".archive-done").click();
  await waitGone(a, LATE);
  await a.locator(".archive-link", { hasText: "Archive (1)" }).waitFor({ timeout: 10000 });
  console.log("✓ A archived it");

  startCli(href);
  await waitPath(() => existsSync(join(NDIR, "archive", id, "card.md")), "the archive never reached the CLI");

  await a.waitForFunction(([id, s]) => globalThis.riftpipe.readFile(`tickets/${id}/card.md`).then((t) => !!t && t.includes(s)), [id, LINE], { timeout: 90000, polling: 300 });
  await a.waitForFunction(([id, f]) => globalThis.riftpipe.readFile(`tickets/${id}/comments/${f}`).then((t) => t !== null), [id, COMMENT_FILE], { timeout: 90000, polling: 300 });
  console.log("✓ the late edit and comment came back to A");

  await sleep(3000);
  if (await hasCard(a, LATE) || await hasCard(a, EDITED)) throw new Error("a half card came back on A's board");
  if (await a.locator(".leftover").count()) throw new Error("the late edit is listed as leftovers");
  console.log("✓ the board shows no half card and no leftovers");

  await a.locator(".archive-link").click();
  await a.locator(".archive-item", { hasText: EDITED }).waitFor({ timeout: 30000 });
  await a.locator(".archive-item", { hasText: EDITED }).locator(".archive-open").click();
  const dlg = a.locator("dialog.drawer");
  await dlg.locator(".detail-archived").waitFor({ timeout: 30000 });
  await dlg.locator(".comment-text", { hasText: `late comment ${rnd}` }).waitFor({ timeout: 30000 });
  await dlg.locator(".detail-description-view", { hasText: LINE }).waitFor({ timeout: 30000 });
  await a.keyboard.press("Escape");
  await dlg.waitFor({ state: "detached", timeout: 10000 });
  console.log("✓ the archive shows the late title, and its read-only pop-up the late text and comment");

  await a.locator(".archive-item", { hasText: EDITED }).locator(".archive-reopen").click();
  await a.locator(".archive-back").click();
  await waitCard(a, EDITED);
  await a.locator(".column", { has: a.locator(".column-title", { hasText: "Todo" }) }).locator(".card", { hasText: EDITED }).waitFor({ timeout: 10000 });

  await waitPath(() => {
    try {
      return !existsSync(join(NDIR, "archive", id, "card.md"))
        && readFileSync(join(NDIR, "tickets", id, "card.md"), "utf8").includes(LINE)
        && readFileSync(join(NDIR, "tickets", id, "row.toml"), "utf8").includes('column = "Todo"')
        && existsSync(join(NDIR, "tickets", id, "comments", COMMENT_FILE));
    } catch { return false; }
  }, "the reopen never reached the CLI with the late edit");
  console.log("✓ reopened with the late edit, on A and the CLI");

  console.log("PASS: a late edit follows the card into the archive and back");
  code = 0;
} catch (e) {
  console.log("FAIL:", e.message);
  console.log("cli stdout (tail):", JSON.stringify(cliOut.slice(-1500)));
} finally {
  await stopCli();
  await browser.close();
}
process.exit(code);
