// WAL votes over the mesh: a browser hosts a board, the CLI joins its share link
// (`riftpipe connect <href> <dir>`), and 👍 votes — frames in the append-only
// `votes.wal` — sync both ways:
//   browser→cli: a vote clicked in the UI lands as a frame line in the CLI's votes.wal.
//   cli→browser: a raw line appended to the CLI's votes.wal (`>>`) is framed by the
//                CLI and shows up in the browser's tally.
//   Both peers hold the SAME agreed order, and the tally (a local view, never
//   synced) is rebuilt from OPFS after a reload.
// Set SHOT_DIR to save a screenshot of the synced board.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";
import { spawn } from "child_process";
import { readdirSync, existsSync, readFileSync, appendFileSync, mkdirSync } from "fs";
import { join } from "path";
import { setTimeout as sleep } from "timers/promises";

const PORT = process.env.PORT || "8147";
const NDIR = process.env.NDIR;
const BIN = process.env.BIN || "./target/debug/riftpipe";
const SHOT_DIR = process.env.SHOT_DIR;
const TITLE = "vote-for-me";
const url = `http://127.0.0.1:${PORT}/`; // no hash: this tab becomes the host
const VOTES = join(NDIR, "my-board", "votes.wal");

const readVotes = () => (existsSync(VOTES) ? readFileSync(VOTES, "utf8") : "");
const nonEmpty = (text) => text.split("\n").filter((l) => l.trim() !== "");

const browser = await chromium.launch();
let cli = null;
let cliOut = "";
let code = 1;
try {
  const page = await browser.newPage();
  page.on("console", (m) => { if (m.type() === "error") console.log("page console:", m.text()); });
  page.on("pageerror", (e) => console.log("pageerror:", e.message));

  await page.goto(url, { waitUntil: "load" });
  await openBoard(page, { timeout: 20000 });

  // The host publishes its ticket into the URL hash once it has a relay address.
  await page.waitForFunction(() => location.hash.length > 1, null, { timeout: 60000 });
  const href = await page.evaluate(() => location.href);
  console.log("share link:", href.slice(0, 60) + "...");

  // The CLI joins the share link — no signaling, straight onto the gossip mesh.
  console.log(`spawning: ${BIN} connect <href> ${NDIR}`);
  cli = spawn(BIN, ["connect", href, NDIR], { stdio: ["ignore", "pipe", "pipe"] });
  cli.stdout.on("data", (d) => { cliOut += d; process.stdout.write("[cli] " + d); });
  cli.stderr.on("data", (d) => process.stdout.write("[cli!] " + d));
  cli.on("exit", (c) => console.log("[cli] exited:", c));

  // Give the CLI a moment to join the topic before the first edit.
  await sleep(5000);

  // --- a card, created in the browser ---
  console.log(`creating card "${TITLE}" in the browser...`);
  const input = page.locator(".add-card input").first();
  await input.fill(TITLE);
  await input.press("Enter");
  await page.waitForSelector(`text=${TITLE}`, { timeout: 10000 });

  let cardPath = null;
  for (let i = 0; i < 300; i++) { // 60s budget
    try {
      const tickets = readdirSync(join(NDIR, "my-board", "tickets"));
      for (const t of tickets) {
        const p = join(NDIR, "my-board", "tickets", t, "card.md");
        if (existsSync(p) && readFileSync(p, "utf8").includes(TITLE)) { cardPath = p; break; }
      }
      if (cardPath) break;
    } catch {}
    await sleep(200);
  }
  if (!cardPath) throw new Error("browser→cli: card.md never appeared on the CLI peer's disk");
  console.log("browser→cli OK:", cardPath, JSON.stringify(readFileSync(cardPath, "utf8").trim()));

  // --- browser → cli: a vote ---
  const art = page.locator("article.card", { hasText: TITLE });
  const count = art.locator(".vote-count");
  await art.locator(".vote-btn").click();
  await count.filter({ hasText: /^1$/ }).waitFor({ timeout: 10000 });
  console.log("vote clicked: the browser tally reads 1");

  const frameRe = /^@\S+ 0 \S+ (\{"card":"[^"]+"\})$/;
  let payload = null;
  for (let i = 0; i < 300 && !payload; i++) { // 60s budget
    for (const l of nonEmpty(readVotes())) {
      const m = l.match(frameRe);
      if (m) payload = m[1];
    }
    if (!payload) await sleep(200);
  }
  if (!payload) throw new Error("browser→cli: the vote frame never appeared in the CLI's votes.wal");
  const cardId = JSON.parse(payload).card;
  console.log("browser→cli OK: frame", payload, "for card", cardId);

  // --- cli → browser: a raw line, as `>>` would append it ---
  appendFileSync(VOTES, payload + "\n");
  await count.filter({ hasText: /^2$/ }).waitFor({ timeout: 60000 });
  console.log("cli→browser OK: the browser tally reads 2");

  // The CLI framed its raw line: exactly 2 frame lines, nothing else.
  let framed = false;
  for (let i = 0; i < 150 && !framed; i++) { // 30s budget
    const lines = nonEmpty(readVotes());
    framed = lines.length === 2 && lines.every((l) => l.startsWith("@"));
    if (!framed) await sleep(200);
  }
  if (!framed) throw new Error("the CLI never framed its raw line (2 @ lines expected)");
  console.log("cli framed its append: 2 frame lines");

  // --- determinism: both peers hold the same agreed order ---
  let same = false;
  let browserOrder = [];
  let cliOrder = [];
  for (let i = 0; i < 150 && !same; i++) { // 30s budget
    browserOrder = (await page.evaluate(() => riftpipe.walEntries("my-board/votes.wal"))).map((e) => e.writer + "/" + e.seq);
    cliOrder = nonEmpty(readVotes()).filter((l) => l.startsWith("@")).map((l) => l.slice(1).split(" ").slice(0, 2).join("/"));
    same = browserOrder.length === 2 && JSON.stringify(browserOrder) === JSON.stringify(cliOrder);
    if (!same) await sleep(200);
  }
  if (!same) throw new Error(`orders differ: browser ${JSON.stringify(browserOrder)} vs cli ${JSON.stringify(cliOrder)}`);
  console.log("identical order:", JSON.stringify(browserOrder));

  if (SHOT_DIR) {
    mkdirSync(SHOT_DIR, { recursive: true });
    const shot = join(SHOT_DIR, "wal-votes.png");
    await page.screenshot({ path: shot, fullPage: true });
    console.log("screenshot:", shot);
  }

  // --- the view is rebuilt from OPFS after a reload ---
  await page.reload({ waitUntil: "load" });
  await page.locator("article.card", { hasText: TITLE }).locator(".vote-count").filter({ hasText: /^2$/ })
    .waitFor({ timeout: 30000 });
  console.log("reload OK: the tally still reads 2");

  console.log("PASS: browser↔CLI WAL sync, identical order, view survives reload");
  code = 0;
} catch (e) {
  console.log("FAIL:", e.message);
  console.log("cli stdout so far:", JSON.stringify(cliOut.slice(-500)));
  console.log("cli votes.wal:", JSON.stringify(readVotes()));
} finally {
  if (cli) cli.kill();
  await browser.close();
}
process.exit(code);
