// Board isolation: a browser's OPFS is one per origin but each board's files live
// in their own directory (keyed by the board topic), so a CLAIMED board's files
// never reach another board this browser opens. B makes card-B on its own board
// and claims it; B then opens A's (open) link — A must NOT get card-B, while B
// sees A's card. Back on its own board, B still has card-B and none of A's.
// (Before per-board scoping, opening A's link primed B's whole tree — claimed or
// not — into A's swarm as plain Sync.)
// B reaches A through the relay: in the gate's smoke lane a local one (deploy/ci/hermetic-net.sh), in the
// periodic tier's run-board-isolation.sh n0's. A's link is handed out before A reaches a relay; the spec
// also checks that it then gains the relay address (`riftpipe:host-ticket`).
// On a failure, SHOTS=<dir> saves a screenshot of each page; the pages' state and console are printed.
import { launchBrowser, openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8128";
const base = `http://127.0.0.1:${PORT}/`;
const rnd = () => Math.random().toString(16).slice(2, 7);
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const hasCard = (page, title) => page.locator(`text=${title}`).count().then((n) => n > 0);
const SHOTS = process.env.SHOTS || "";
const T0 = Date.now();
const t = () => `+${((Date.now() - T0) / 1000).toFixed(1)}s`;
const consoleLines = [];
const pages = {};
const watchPage = (name, page) => {
  pages[name] = page;
  page.on("console", (m) => consoleLines.push(`${t()} ${name} ${m.type()}: ${m.text()}`));
  page.on("pageerror", (e) => consoleLines.push(`${t()} ${name} pageerror: ${e.message}`));
};

async function addCard(page, title) {
  const input = page.locator(".add-card input").first();
  await input.fill(title);
  await input.press("Enter");
  await page.waitForSelector(`text=${title}`, { timeout: 10000 });
}

const browser = await launchBrowser();
let code = 1;
try {
  // A: host of an open board, with card-A.
  const a = await (await browser.newContext()).newPage();
  watchPage("A", a);
  await a.goto(base, { waitUntil: "load" });
  await openBoard(a, { timeout: 20000 });
  await a.waitForFunction(() => !!globalThis.riftpipe?.boardLink?.(), { timeout: 40000 });
  const firstA = await a.evaluate(() => globalThis.riftpipe.boardLink());
  // A link is hex(postcard((secret, EndpointAddr))): byte 64 counts the host's addresses.
  await a.waitForFunction(() => parseInt(globalThis.riftpipe.boardLink().slice(128, 130), 16) > 0, null, {
    timeout: 40000,
  });
  const ticketA = await a.evaluate(() => globalThis.riftpipe.boardLink());
  console.log(t(), `A's link has its relay address (${firstA === ticketA ? "from the start" : "updated after the board opened"})`);
  const titleA = "cardA-" + rnd();
  await addCard(a, titleA);
  console.log(t(), `A hosts an open board + made ${titleA}`);

  // B: its own context and board — card-B, then claim it.
  const b = await (await browser.newContext()).newPage();
  watchPage("B", b);
  await b.goto(base, { waitUntil: "load" });
  await openBoard(b, { timeout: 20000 });
  // ticketB is B's link once it has its relay address, as for A. The first link has none, and back on its
  // own board B answers with its current address, so an address-less ticketB only matched for the moment
  // the switch shows the stored link, before irohConnect returns (tk_8a2e8611).
  await b.waitForFunction(() => parseInt(globalThis.riftpipe?.boardLink?.()?.slice(128, 130) ?? "0", 16) > 0, null, {
    timeout: 40000,
  });
  const ticketB = await b.evaluate(() => globalThis.riftpipe.boardLink());
  const titleB = "cardB-" + rnd();
  await addCard(b, titleB);
  await b.locator(".lock-btn").click();
  await b.waitForFunction(() => {
    const s = window.riftpipe.authState();
    return s.locked && s.isAuthor;
  }, null, { timeout: 10000 });
  console.log(t(), `B made ${titleB} on its own board and claimed it`);

  // B opens A's link (same context: same OPFS + identity).
  await b.goto(base + "#" + ticketA, { waitUntil: "load" });
  await b.reload({ waitUntil: "load" });
  await openBoard(b, { timeout: 20000 });
  await b.waitForSelector(`text=${titleA}`, { timeout: 30000 });
  console.log(t(), "✓ B joined A's board and reads A's card");
  if (await hasCard(b, titleB)) throw new Error("B's claimed card is showing on A's board in B's tab");

  // Give B's (would-be) prime ample time to cross, then check A.
  await wait(5000);
  if (await hasCard(a, titleB)) throw new Error("claimed board B's card leaked into board A");
  console.log(t(), "✓ claimed board B's card did NOT reach board A");

  // A's board joined B's list beside its own; back on its own board (the switcher), B has card-B
  // and none of A's.
  const options = await b.$$eval(".board-select option", (els) => els.map((e) => e.value));
  if (options.length !== 3 || !options.includes("b:my-board") || !options.includes("all")) {
    throw new Error(`B's switcher should list both boards and All, got ${JSON.stringify(options)}`);
  }
  await b.selectOption(".board-select", "b:my-board");
  await b.waitForURL(/[?&]b=my-board(&|$)/, { timeout: 20000 });
  // Meanwhile A's mesh is "reconnecting" (it lost B, its only neighbor) and B's is "waiting" (alone on its own
  // board), both with 0 peers: expected here.
  await b.waitForFunction((t) => globalThis.riftpipe.boardLink() === t, ticketB, { timeout: 20000 });
  await b.waitForSelector(`text=${titleB}`, { timeout: 20000 });
  await wait(1500);
  if (await hasCard(b, titleA)) throw new Error("board A's card leaked into B's own board");
  console.log(t(), "✓ B's own board kept card-B and got none of A's");

  console.log("PASS: boards are isolated — a claimed board's files never reach another board");
  code = 0;
} catch (e) {
  console.log("FAIL:", t(), e.message);
  for (const [name, p] of Object.entries(pages)) {
    try {
      const state = await p.evaluate(() => ({
        url: location.href,
        link: globalThis.riftpipe?.boardLink?.() ?? null,
        mesh: globalThis.riftpipe?.meshStatus?.() ?? null,
        cards: [...document.querySelectorAll(".card .title")].map((c) => c.textContent),
      }));
      console.log(`${name}:`, JSON.stringify(state));
      if (SHOTS) await p.screenshot({ path: `${SHOTS}/board-isolation-${name}.png`, fullPage: true });
    } catch (err) {
      console.log(`${name}: no state (${err.message})`);
    }
  }
  console.log("----- console -----\n" + consoleLines.join("\n"));
} finally {
  await browser.close();
}
process.exit(code);
