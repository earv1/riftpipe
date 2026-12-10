// A `.wal` log over the mesh, browser ↔ CLI: a browser hosts a board, the CLI joins its share
// link (`riftpipe connect <href> <dir>`), and frames of the append-only `log.wal` sync both ways:
//   browser→cli: `riftpipe.walAppend` in the page lands as a frame line in the CLI's log.wal.
//   cli→browser: a raw line appended to the CLI's log.wal (`>>`) is framed by the CLI and
//                shows up in the browser's `riftpipe.walEntries`.
//   Both peers hold the SAME agreed order, and the browser's copy survives a reload (OPFS).
// The kanban app is only the page that hosts the board: no card UI is used.
import { chromium } from "playwright";
import { spawn } from "child_process";
import { existsSync, readFileSync, appendFileSync } from "fs";
import { join } from "path";
import { setTimeout as sleep } from "timers/promises";

const PORT = process.env.PORT || "8147";
const NDIR = process.env.NDIR;
const BIN = process.env.BIN || "./target/debug/riftpipe";
const url = `http://127.0.0.1:${PORT}/`; // no hash: this tab becomes the host
const WAL = "log.wal";
const CLI_WAL = join(NDIR, WAL);
const FROM_BROWSER = '{"from":"browser"}';
const FROM_CLI = '{"from":"cli"}';

const readCliWal = () => (existsSync(CLI_WAL) ? readFileSync(CLI_WAL, "utf8") : "");
const nonEmpty = (text) => text.split("\n").filter((l) => l.trim() !== "");
const browserEntries = (page) => page.evaluate((p) => riftpipe.walEntries(p), WAL);

const browser = await chromium.launch();
let cli = null;
let cliOut = "";
let code = 1;
try {
  const page = await browser.newPage();
  page.on("console", (m) => { if (m.type() === "error") console.log("page console:", m.text()); });
  page.on("pageerror", (e) => console.log("pageerror:", e.message));

  await page.goto(url, { waitUntil: "load" });
  await page.waitForSelector(".first-board input[name=board-name]", { timeout: 20000 });
  await page.locator(".first-board input[name=board-name]").fill("WAL");
  await page.locator(".first-board button[type=submit]").click();
  await page.waitForSelector(".add-card input", { timeout: 20000 });

  // The host has its ticket (its board link) once it has a relay address.
  await page.waitForFunction(() => !!globalThis.riftpipe?.boardLink?.(), null, { timeout: 60000 });
  const href = await page.evaluate(() => globalThis.riftpipe.shareLink()); // the Share dialog's invite
  console.log("share link:", href.slice(0, 60) + "...");

  // The CLI joins the share link — no signaling, straight onto the gossip mesh.
  console.log(`spawning: ${BIN} connect <href> ${NDIR}`);
  cli = spawn(BIN, ["connect", href, NDIR], { stdio: ["ignore", "pipe", "pipe"] });
  cli.stdout.on("data", (d) => { cliOut += d; process.stdout.write("[cli] " + d); });
  cli.stderr.on("data", (d) => process.stdout.write("[cli!] " + d));
  cli.on("exit", (c) => console.log("[cli] exited:", c));

  // Give the CLI a moment to join the topic before the first append.
  await sleep(5000);

  // --- browser → cli: one appended frame ---
  await page.evaluate(([p, s]) => riftpipe.walAppend(p, s), [WAL, FROM_BROWSER]);
  const frameRe = /^@\S+ \S+ \S+ (.*)$/;
  let framed = false;
  for (let i = 0; i < 300 && !framed; i++) { // 60s budget
    framed = nonEmpty(readCliWal()).some((l) => l.match(frameRe)?.[1] === FROM_BROWSER);
    if (!framed) await sleep(200);
  }
  if (!framed) throw new Error("browser→cli: the frame never appeared in the CLI's log.wal");
  console.log("browser→cli OK:", FROM_BROWSER);

  // --- cli → browser: a raw line, as `>>` would append it ---
  appendFileSync(CLI_WAL, FROM_CLI + "\n");
  let seen = false;
  for (let i = 0; i < 300 && !seen; i++) { // 60s budget
    seen = (await browserEntries(page)).some((e) => e.payload === FROM_CLI);
    if (!seen) await sleep(200);
  }
  if (!seen) throw new Error("cli→browser: the CLI's raw line never reached the browser");
  console.log("cli→browser OK:", FROM_CLI);

  // The CLI framed its raw line: exactly 2 frame lines, nothing else.
  let twoFrames = false;
  for (let i = 0; i < 150 && !twoFrames; i++) { // 30s budget
    const lines = nonEmpty(readCliWal());
    twoFrames = lines.length === 2 && lines.every((l) => l.startsWith("@"));
    if (!twoFrames) await sleep(200);
  }
  if (!twoFrames) throw new Error("the CLI never framed its raw line (2 @ lines expected)");
  console.log("cli framed its append: 2 frame lines");

  // --- determinism: both peers hold the same agreed order ---
  let same = false;
  let browserOrder = [];
  let cliOrder = [];
  for (let i = 0; i < 150 && !same; i++) { // 30s budget
    browserOrder = (await browserEntries(page)).map((e) => e.writer + "/" + e.seq);
    cliOrder = nonEmpty(readCliWal()).filter((l) => l.startsWith("@")).map((l) => l.slice(1).split(" ").slice(0, 2).join("/"));
    same = browserOrder.length === 2 && JSON.stringify(browserOrder) === JSON.stringify(cliOrder);
    if (!same) await sleep(200);
  }
  if (!same) throw new Error(`orders differ: browser ${JSON.stringify(browserOrder)} vs cli ${JSON.stringify(cliOrder)}`);
  console.log("identical order:", JSON.stringify(browserOrder));

  // --- the browser's copy is read back from OPFS after a reload ---
  await page.reload({ waitUntil: "load" });
  await page.waitForSelector(".add-card input", { timeout: 30000 });
  let after = [];
  for (let i = 0; i < 150; i++) { // 30s budget
    after = (await browserEntries(page)).map((e) => e.writer + "/" + e.seq);
    if (JSON.stringify(after) === JSON.stringify(browserOrder)) break;
    await sleep(200);
  }
  if (JSON.stringify(after) !== JSON.stringify(browserOrder)) {
    throw new Error(`after reload: ${JSON.stringify(after)}, expected ${JSON.stringify(browserOrder)}`);
  }
  console.log("reload OK: the same 2 entries, same order");

  console.log("PASS: browser↔CLI WAL sync, identical order, survives reload");
  code = 0;
} catch (e) {
  console.log("FAIL:", e.message);
  console.log("cli stdout so far:", JSON.stringify(cliOut.slice(-500)));
  console.log("cli log.wal:", JSON.stringify(readCliWal()));
} finally {
  if (cli) cli.kill();
  await browser.close();
}
process.exit(code);
