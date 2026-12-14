// N-browser gossip mesh (default 5): A hosts, the rest join A's link — NO
// reload crutch (a join must be clean on first load). Two phases:
//   1. staged joins — each peer adds a card right after joining; everyone
//      must converge (late joiners get history via catch-up).
//   2. LIVE — after ALL peers are in, every peer adds a second card; everyone
//      must see everything WITHOUT any reload. (The reported bug: a third
//      peer needed a refresh to sync.)
// On a timeout, sample OPFS and the DOM again: a card already materialized but still
// not visible has a different failure path from a card that hasn't reached OPFS.
import assert from "node:assert/strict";
import { launchBrowser, openBoard } from "./boards.mjs";
import { pageNow, phaseSummary, tracePerf } from "./addTiming.mjs";

const PORT = process.env.PORT || "8129";
const N = parseInt(process.env.PEERS || "5", 10);
const base = `http://127.0.0.1:${PORT}/`;
const rnd = () => Math.random().toString(16).slice(2, 7);
const names = Array.from({ length: N }, (_, i) => String.fromCharCode(65 + i));

// ms each addCard took to show the page its own new card (printed at the end).
const ownAddMs = [];
// How long a page gets to show its own new card. Measured on hal (tk_b244c31b): idle max 1.9 s
// (140 adds), and periodic runs that pass take at most 105 s. The periodic failures of 12-06 and
// 12-09 were adds that went past the old 15 s. Next to a busy cargo build (runs of 72-284 s, which
// is harsher than the periodic tier), most adds took 1-12 s, but the second tab's (A2's) phase 4 add
// took up to 41.9 s. 60 s covers that and matches this test's other convergence waits.
const OWN_ADD_TIMEOUT_MS = 60000;
const BOARD_OPEN_TIMEOUT_MS = 20000;
const BOARD_MD = "# My Board\n\n- Backlog\n- Doing\n- Done\n";

async function openMeshBoard(name, pg, onSettled) {
  const t0 = Date.now();
  try {
    try {
      await openBoard(pg, { timeout: BOARD_OPEN_TIMEOUT_MS });
    } finally {
      onSettled?.();
    }
  } catch (e) {
    const state = await pg.evaluate(() => ({
      firstBoard: !!document.querySelector(".first-board"),
      syncingColumns: !!document.querySelector(".board-columns-syncing"),
      loading: !!document.querySelector(".loading"),
      mesh: globalThis.riftpipe?.meshStatus?.(),
      refreshes: globalThis.riftpipe?.boardRefreshes?.(),
    })).catch(() => null);
    console.log(`DIAG ${name} board open: ${JSON.stringify(state)} · ${await phaseSummary(pg, 0)}`);
    throw e;
  }
  console.log(`OPEN ${name} ${Date.now() - t0} ms after load: ${await phaseSummary(pg, 0)}`);
}

// Add a card on `pg` and wait for the page to show it; a timeout is diagnosed, then thrown.
async function addCard(name, pg, title, delivery) {
  const since = await pageNow(pg);
  const t0 = Date.now();
  const inp = pg.locator(".add-card input").first();
  await inp.fill(title);
  delivery?.("submit-start", title);
  await inp.press("Enter");
  delivery?.("submit-end", title);
  try {
    await pg.waitForSelector(`text=${title}`, { timeout: OWN_ADD_TIMEOUT_MS });
  } catch (e) {
    console.log(`ADD ${name} not shown: ${await phaseSummary(pg, since)}`);
    await diagnose(`${name}(own add)`, pg, title, { ownAdd: true });
    throw e;
  }
  ownAddMs.push(Date.now() - t0);
  console.log(`ADD ${name} ${Date.now() - t0} ms: ${await phaseSummary(pg, since)}`);
}

// addCard, not thrown: the ms it took, or null after diagnose() on a timeout.
async function addCardSeen(name, pg, title, delivery) {
  try {
    await addCard(name, pg, title, delivery);
    return ownAddMs[ownAddMs.length - 1];
  } catch {
    return null;
  }
}

// Wait for `title` in pg's DOM: the ms since `since`, or null after diagnose() on a timeout.
async function seen(name, pg, title, timeout, since) {
  try {
    await pg.waitForSelector(`text=${title}`, { timeout });
    return Date.now() - since;
  } catch {
    await diagnose(name, pg, title);
    return null;
  }
}

// Card titles in the page's synced tree (OPFS truth, not DOM): each tickets/<id>/card.md's `# title`.
async function opfsTitles(pg) {
  return await pg.evaluate(async () => {
    const titles = [];
    for (const id of await globalThis.riftpipe.listDir("tickets")) {
      const md = await globalThis.riftpipe.readFile(`tickets/${id}/card.md`);
      if (md !== null) titles.push(md.split("\n")[0].replace(/^#\s*/, "").trim());
    }
    return titles;
  }).catch(() => null);
}

async function diagnose(name, pg, missing, { ownAdd = false } = {}) {
  const opfs = await opfsTitles(pg);
  const inOpfs = opfs ? opfs.includes(missing) : "unknown";
  const inDom = await pg.locator(".card .title", { hasText: missing }).first().isVisible().catch(() => "unknown");
  const peers = await pg.evaluate(() => globalThis.riftpipe.connectedPeers()).catch(() => "n/a");
  const stats = await pg.evaluate(() => globalThis.riftpipe.meshStats()).catch(() => "n/a");
  const addError = ownAdd ? await pg.locator(".add-card .form-error").allTextContents().catch(() => []) : [];
  const refreshes = await pg.evaluate(() => globalThis.riftpipe.boardRefreshes()).catch(() => "n/a");
  console.log(
    `DIAG ${name}: timed out seeing "${missing}" · at diagnosis in OPFS: ${inOpfs}, visible: ${inDom} · ` +
    `board refreshes: ${refreshes} · connectedPeers: ${JSON.stringify(peers)} · meshStats: ${JSON.stringify(stats)} · ` +
    `addErrors: ${JSON.stringify(addError)} · ${await phaseSummary(pg, 0)}`,
  );
}

async function expectAll(pages, titles) {
  let failed = 0;
  for (const [name, pg] of pages) {
    for (const t of titles) {
      try {
        await pg.waitForSelector(`text=${t}`, { timeout: 60000 });
      } catch {
        failed++;
        await diagnose(name, pg, t);
      }
    }
    if (!failed) console.log(`${name} sees all ${titles.length} cards`);
  }
  return failed;
}

const meshCpu = process.env.TRACE_MESH_CPU === "1" ? (await import("./trace-mesh-cpu.mjs")).traceMeshCpu() : null;
const protocol = process.env.TRACE_A2_PROTOCOL === "1";
const traceDelivery = protocol || process.env.TRACE_A2_OPEN === "1"
  ? (await import("./trace-mesh-delivery.mjs")).traceMeshDelivery : null;
const phases12Started = performance.now();
const browser = await launchBrowser();
// A browser context (profile) whose pages record long tasks for the ADD lines.
const newContext = async () => {
  const c = await browser.newContext();
  await tracePerf(c);
  return c;
};
let code = 1;
try {
  // A hosts.
  const a = await (await newContext()).newPage();
  a.on("pageerror", (e) => console.log("A pageerror:", e.message));
  await a.goto(base, { waitUntil: "load" });
  await openMeshBoard("A", a);
  // A host can edit before the endpoint reaches a relay. Join with the addressed ticket,
  // not the earlier id-only ticket (which requires endpoint discovery to work).
  await a.waitForFunction(() => parseInt(globalThis.riftpipe?.boardLink?.()?.slice(128, 130) ?? "0", 16) > 0, null, { timeout: 40000 });
  const ticket = await a.evaluate(() => globalThis.riftpipe.boardLink());
  await a.evaluate((md) => globalThis.riftpipe.writeFile("board.md", md), BOARD_MD);
  await a.waitForSelector('section[data-column="Backlog"] .add-card input', { timeout: BOARD_OPEN_TIMEOUT_MS });
  const pages = [["A", a]];
  const round1 = ["A-" + rnd()];
  await addCard("A", a, round1[0]);
  console.log(`A hosts (ticket ${ticket.length}c) + made ${round1[0]}`);

  // Peers join sequentially — first load only, NO reload.
  for (let i = 1; i < N; i++) {
    const name = names[i];
    const pg = await (await newContext()).newPage();
    pg.on("pageerror", (e) => console.log(`${name} pageerror:`, e.message));
    if (i === 1) {
      // Keep the real board.md in flight on B until we can inspect the UI. Deleting it on A
      // would instead simulate a legacy board, where catch-up can legitimately allow Todo.
      await pg.addInitScript(() => {
        const getFileHandle = FileSystemDirectoryHandle.prototype.getFileHandle;
        const release = new Promise((resolve) => { globalThis.releaseBoardMd = resolve; });
        FileSystemDirectoryHandle.prototype.getFileHandle = async function (name, options) {
          if (name === "board.md" && options?.create) {
            globalThis.boardMdInFlight = true;
            await release;
          }
          return getFileHandle.call(this, name, options);
        };
      });
    }
    await pg.goto(base + "#" + ticket, { waitUntil: "load" });
    if (i === 1) {
      await pg.waitForFunction(() => globalThis.boardMdInFlight === true, null, { timeout: BOARD_OPEN_TIMEOUT_MS });
      await pg.waitForSelector(".board-columns-syncing", { timeout: BOARD_OPEN_TIMEOUT_MS });
      assert.equal(await pg.locator(".add-card input").count(), 0, "B cannot add before board.md arrives");
      await pg.evaluate(() => { globalThis.releaseBoardMd(); });
    }
    await openMeshBoard(name, pg);
    assert.equal(await pg.locator(".column-title").first().textContent(), "Backlog", `${name} adds to the synced first column`);
    pages.push([name, pg]);
    const t = `${name}-` + rnd();
    round1.push(t);
    await addCard(name, pg, t);
    console.log(`${name} joined + made ${t}`);
  }

  console.log(`== phase 1: ${N} peers, staged-join convergence ==`);
  let failures = await expectAll(pages, round1);

  console.log("== phase 2: LIVE edits after all peers joined ==");
  const round2 = [];
  for (const [name, pg] of pages) {
    const t = `${name}-live-` + rnd();
    round2.push(t);
    await addCard(name, pg, t);
  }
  failures += await expectAll(pages, round2);
  console.log(`PHASES 1-2 ELAPSED: ${Math.round(performance.now() - phases12Started)} ms`);
  if (failures === 0) console.log("PASS PHASES 1-2: all established peers converged");

  console.log("== phase 3: solo tab pastes the share link (hashchange join, no reload) ==");
  const solo = await (await newContext()).newPage();
  solo.on("pageerror", (e) => console.log("SOLO pageerror:", e.message));
  await solo.goto(base, { waitUntil: "load" }); // no hash → it hosts its own board
  await openMeshBoard("SOLO (host)", solo);
  // Simulate pasting A's link into the address bar of the open tab.
  await solo.evaluate((t) => { location.hash = t; }, ticket);
  // Its URL says ?b=my-board, which its list already has (its own board): the Add-board dialog
  // asks for a label for A's board, prefilled with a free one.
  await solo.waitForSelector(".add-board-dialog", { timeout: 20000 });
  await solo.locator(".add-board-dialog button[type=submit]").click();
  await solo.waitForURL(/[?&]b=my-board-2/, { timeout: 20000 });
  await solo.waitForSelector('section[data-column="Backlog"] .add-card input', { timeout: BOARD_OPEN_TIMEOUT_MS });
  assert.equal(await solo.evaluate(() => globalThis.riftpipe.readFile("board.md")), BOARD_MD);
  assert.equal(await solo.locator('.column-title').first().textContent(), "Backlog");
  assert.ok(await solo.locator('section[data-column="Backlog"] .add-card input').isEnabled());
  console.log("PASS PHASE 3 BOARD OPEN: SOLO Backlog and durable host metadata");
  const soloCard = "SOLO-live-" + rnd();
  const t2 = `A-after-solo-` + rnd();
  await addCard("A", a, t2); // A edits after the paste — does the solo tab get it?
  let soloFailures = 0;
  try {
    await solo.waitForSelector(`text=${t2}`, { timeout: 60000 });
    console.log("solo tab received A's post-paste card (join worked, no reload)");
  } catch {
    soloFailures++;
    await diagnose("SOLO", solo, t2);
  }
  // And does the solo tab's own edit reach A?
  if ((await addCardSeen("SOLO", solo, soloCard)) === null) soloFailures++;
  else if ((await seen("A", a, soloCard, 60000, Date.now())) === null) soloFailures++;
  else console.log("A received the solo tab's card");
  failures += soloFailures;
  if (soloFailures === 0) console.log("PASS PHASE 3: SOLO hashchange join and two-way edits");

  console.log("== phase 4: second tab in the SAME profile (shared OPFS + identity) ==");
  // Same context = same browser profile: this is the reported repro — a
  // sibling tab's edits are already in shared OPFS, but the other tab's UI
  // must find out via BroadcastChannel, not a manual refresh.
  const a2 = await a.context().newPage();
  a2.on("pageerror", (e) => console.log("A2 pageerror:", e.message));
  const deliveryA2 = await traceDelivery?.(a2, "A2", { boardOpen: true, protocol });
  meshCpu?.("navigation-start");
  deliveryA2?.("navigation-start", "document");
  try {
    await a2.goto(base, { waitUntil: "load" });
  } finally {
    deliveryA2?.("navigation-settled", "document");
    meshCpu?.("navigation-settled");
  }
  meshCpu?.("selector-start");
  await openMeshBoard("A2", a2, () => meshCpu?.("open-settled"));
  if (traceDelivery) await traceDelivery(a, "A1", { protocol });
  const deliveryB = await traceDelivery?.(pages[1][1], "B", { protocol });
  meshCpu?.("start", "phase4");
  const tTab = "A2-tab-" + rnd();
  let tabFailures = 0;
  let since = Date.now();
  const tabAddMs = await addCardSeen("A2", a2, tTab, deliveryA2);
  if (tabAddMs === null) tabFailures++;
  const siblingMs = await seen("A1(sibling)", a, tTab, 15000, since); // no reload!
  if (siblingMs === null) tabFailures++;
  else console.log(`tab A1 saw sibling tab A2's card without a refresh (ms from the add: A2 ${tabAddMs}, A1 ${siblingMs})`);
  // And the reverse: a REMOTE peer's edit must reach BOTH same-profile tabs.
  const tRemote = "B-to-tabs-" + rnd();
  since = Date.now();
  const remoteAddMs = await addCardSeen("B", pages[1][1], tRemote, deliveryB);
  if (remoteAddMs === null) tabFailures++;
  const remoteMs = [`B ${remoteAddMs}`];
  for (const [nm, pg] of [["A1", a], ["A2", a2]]) {
    const ms = await seen(`${nm}(remote→tabs)`, pg, tRemote, 60000, since);
    if (ms === null) tabFailures++;
    remoteMs.push(`${nm} ${ms}`);
  }
  console.log(`${tabFailures ? "phase 4 sightings" : "remote edit reached both same-profile tabs"} (ms from B's add: ${remoteMs.join(", ")})`);
  failures += tabFailures;
  meshCpu?.("settled", "phase4");
  if (tabFailures === 0) console.log("PASS PHASE 4: same-profile tabs and remote edit");

  const rm = await a.evaluate(() => globalThis.riftpipe.routingMap()).catch(() => null);
  console.log("routing map (A's view):", JSON.stringify(rm));
  for (const [nm, pg] of [...pages, ["A2", a2]]) {
    const stats = await pg.evaluate(() => globalThis.riftpipe.meshStats()).catch(() => "n/a");
    console.log(`meshStats ${nm}: ${JSON.stringify(stats)}`);
  }

  if (failures === 0) {
    console.log(`PASS: ${N}-peer mesh — staged joins AND live edits all converge, zero reloads`);
    code = 0;
  } else {
    console.log(`FAIL: ${failures} missing card sightings (see DIAG lines)`);
  }
} catch (e) {
  console.log("FAIL:", e.message);
} finally {
  console.log(`own-add render ms (every addCard that showed): ${JSON.stringify(ownAddMs)}`);
  await browser.close();
}
process.exit(code);
