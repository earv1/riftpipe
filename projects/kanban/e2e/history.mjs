// End-to-end test of the history view over the real sealed mesh:
//   - the board-wide Activity panel and per-card History update live on both
//     peers (no reload), with "You" vs a peer's handle + short id;
//   - per-keystroke title saves coalesce into ONE card.edit;
//   - events/* changes never re-render the board (boardRefreshes unchanged);
//   - malformed event lines from a peer are dropped, not rendered or fatal;
//   - mesh.merge rows hide behind "Show sync events";
//   - 120 concurrent appends lose nothing and rotate into immutable segments,
//     which sync to the peer byte-for-byte (after one settling append — gossip
//     drops under a burst are only repaired by the next push or a neighbour
//     join; appends re-push recently rotated segments for 30 s);
//   - on a claimed board the log is sealed like content: a late joiner and an
//     unapproved peer (both provably connected) can't read the owner's
//     post-claim events — until the owner approves the joiner.
//
// Run: node e2e/history.mjs   (needs `vite preview` on PORT, default 8142)
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8142";
const base = `http://127.0.0.1:${PORT}/`;
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };

// Poll `fn` every 200 ms until it returns a truthy value; `null` on timeout.
async function until(fn, ms = 10000) {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    const v = await fn();
    if (v) return v;
    await wait(200);
  }
  return null;
}
async function addCard(page, title) {
  const i = page.locator(".add-card input").first();
  await i.fill(title); await i.press("Enter");
  await page.waitForSelector(".card .title", { timeout: 8000 });
}
async function join(browser, ticket) {
  const p = await (await browser.newContext()).newPage();
  await p.goto(base + "#" + ticket, { waitUntil: "load" });
  await openBoard(p, { timeout: 20000 });
  return p;
}
// A late joiner of a claimed board can't write, so it never shows an add-card input (App.tsx
// hides AddCard when readOnly) and `openBoard` would time out. Wait until its board session is
// up instead (authState's `device` is "" before that); the caller checks the auth state itself.
async function joinClaimed(browser, ticket) {
  const p = await (await browser.newContext()).newPage();
  await p.goto(base + "#" + ticket, { waitUntil: "load" });
  await p.waitForFunction(() => {
    try { return !!globalThis.riftpipe.authState().device; } catch { return false; }
  }, null, { timeout: 20000 });
  return p;
}
const authState = (page) => page.evaluate(() => window.riftpipe.authState());
async function waitState(page, pred, ms = 10000) {
  const end = Date.now() + ms;
  while (Date.now() < end) { const s = await authState(page); if (pred(s)) return s; await wait(250); }
  return authState(page);
}
// The raw merged log; step 9b deliberately syncs malformed lines, so keep objects.
const ev = (page) => page.evaluate(async () =>
  (await window.riftpipe.readEvents()).filter((e) => e !== null && typeof e === "object"));
// The rendered event rows under `scope` (".activity" or ".drawer .card-history").
const rows = (page, scope) =>
  page.$$eval(`${scope} .event-row`, (els) =>
    els.map((el) => ({
      kind: el.dataset.kind,
      who: el.querySelector(".event-who")?.textContent ?? "",
      what: el.querySelector(".event-what")?.textContent ?? "",
      when: el.querySelector(".event-when")?.textContent ?? "",
      dt: el.querySelector(".event-when")?.getAttribute("datetime") ?? "",
    })),
  );
const sameList = (x, y) => JSON.stringify(x) === JSON.stringify(y);

const browser = await chromium.launch({ headless: true });
try {
  // 1. Setup: A hosts, B joins; both open the Activity panel.
  const a = await (await browser.newContext()).newPage();
  await a.goto(base, { waitUntil: "load" });
  await openBoard(a, { timeout: 20000 });
  await a.waitForFunction(() => !!globalThis.riftpipe?.boardLink?.(), { timeout: 40000 });
  const ticket = await a.evaluate(() => globalThis.riftpipe.boardLink());
  const aId = await a.evaluate(() => window.riftpipe.deviceId());
  const aShort = aId.slice(0, 8);
  const b = await join(browser, ticket);
  await wait(1500);
  for (const p of [a, b]) {
    await p.locator(".activity-toggle").click();
    await p.waitForSelector(".activity", { timeout: 5000 });
  }
  console.log(`A hosting (device ${aShort}…); B joined; Activity open on both`);

  // 1b. The open panel: focus moved into it, the toggle reports it, and the
  // topbar buttons stay visible beside it (not under it).
  const panelUi = await a.evaluate(() => {
    const t = document.querySelector(".activity-toggle").getBoundingClientRect();
    const nb = document.querySelector(".new-board").getBoundingClientRect();
    const p = document.querySelector(".activity").getBoundingClientRect();
    return {
      expanded: document.querySelector(".activity-toggle").getAttribute("aria-expanded"),
      focusInPanel: !!document.activeElement?.closest(".activity"),
      closeLabel: document.querySelector(".activity-close").getAttribute("aria-label"),
      clear: t.right <= p.left && nb.right <= p.left,
    };
  });
  if (panelUi.expanded !== "true") fail(`toggle should have aria-expanded=true, got ${panelUi.expanded}`);
  if (!panelUi.focusInPanel) fail("opening Activity should move focus into the panel");
  if (!panelUi.closeLabel) fail("the panel's × should have an aria-label");
  if (!panelUi.clear) fail("the Activity/New board buttons should sit left of the open panel, not under it");
  console.log("✓ panel a11y: focus moved in, aria-expanded, labelled close; topbar buttons not covered");

  // 2. Own event shows as "You".
  await addCard(a, "alpha");
  const own = await until(async () =>
    (await rows(a, ".activity")).find((r) => r.what === "created “alpha” in Todo" && r.who.startsWith("You")));
  if (!own) fail(`A's Activity should show 'You · created “alpha” in Todo', got ${JSON.stringify(await rows(a, ".activity"))}`);
  console.log("✓ A's own event appears live as", JSON.stringify(own.who));

  // 3. Live on the peer, labelled with A's handle + short id (not "You").
  const peer = await until(async () =>
    (await rows(b, ".activity")).find((r) => r.what === "created “alpha” in Todo"), 15000);
  if (!peer) fail(`B's Activity should show A's card.create live, got ${JSON.stringify(await rows(b, ".activity"))}`);
  if (!peer.who.includes(aShort) || peer.who.startsWith("You")) fail(`B should label A's row with ${aShort}, got ${JSON.stringify(peer.who)}`);
  console.log("✓ B sees A's event live, labelled", JSON.stringify(peer.who));

  // 4. Move into Done (done follows the column) → "moved … to Done" on the peer.
  await a.locator(".card", { hasText: "alpha" }).dragTo(a.locator(".column", { has: a.locator(".column-title", { hasText: "Done" }) }));
  if (!(await until(async () => (await rows(b, ".activity")).some((r) => r.what === "moved “alpha” from Todo to Done"), 15000))) {
    fail(`B's Activity should show 'moved “alpha” from Todo to Done', got ${JSON.stringify(await rows(b, ".activity"))}`);
  }
  console.log("✓ B sees the move into Done live");

  // 5. Rename via per-keystroke live saves → exactly one settled card.edit.
  const cardId = (await ev(a)).find((e) => e.kind === "card.create" && e.title === "alpha")?.id;
  if (!cardId) fail("A should have a card.create event for alpha");
  await a.locator(".card .title-link", { hasText: "alpha" }).click();
  await a.waitForSelector(".drawer .detail-title", { timeout: 8000 });
  await a.locator(".drawer .detail-title").click();
  await a.keyboard.press("End");
  await a.locator(".drawer .detail-title").pressSequentially("-renamed", { delay: 40 });
  await wait(2500);
  const edits = (await ev(a)).filter((e) => e.kind === "card.edit" && e.field === "title" && e.id === cardId);
  if (edits.length !== 1) fail(`typing a rename should log exactly 1 title card.edit, got ${edits.length}: ${JSON.stringify(edits)}`);
  if (edits[0].value !== "alpha-renamed") fail(`the card.edit should carry the final title, got ${JSON.stringify(edits[0])}`);
  console.log("✓ 8 keystrokes coalesced into 1 card.edit (value alpha-renamed)");

  // 6. Per-card History in the drawer, newest first.
  const expected = ["commented", "renamed to “alpha-renamed”", "moved from Todo to Done", "created in Todo"];
  await a.locator(".drawer .add-comment textarea").fill("hello history");
  await a.locator(".drawer .add-comment button").click();
  const aHist = await until(async () => {
    const w = (await rows(a, ".drawer .card-history")).map((r) => r.what).slice(0, 4);
    return sameList(w, expected) ? w : null;
  });
  if (!aHist) fail(`A's card History should be ${JSON.stringify(expected)}, got ${JSON.stringify(await rows(a, ".drawer .card-history"))}`);
  await a.locator(".drawer-close").click();
  await a.waitForSelector(".drawer", { state: "detached", timeout: 8000 });
  console.log("✓ A's card History:", JSON.stringify(aHist));

  // 7. Same History on B.
  if (!(await until(async () => (await b.locator(".card .title", { hasText: "alpha-renamed" }).count()) > 0, 15000))) {
    fail("B should receive the renamed card alpha-renamed");
  }
  await b.locator(".card .title-link", { hasText: "alpha-renamed" }).click();
  await b.waitForSelector(".drawer .card-history", { timeout: 8000 });
  const bHist = await until(async () => {
    const w = (await rows(b, ".drawer .card-history")).map((r) => r.what).slice(0, 4);
    return sameList(w, expected) ? w : null;
  }, 15000);
  if (!bHist) fail(`B's card History should be ${JSON.stringify(expected)}, got ${JSON.stringify(await rows(b, ".drawer .card-history"))}`);
  await b.locator(".drawer-close").click();
  await b.waitForSelector(".drawer", { state: "detached", timeout: 8000 });
  console.log("✓ B's card History matches");

  // 8. Relative times with a machine-readable datetime.
  const aRows = await rows(a, ".activity");
  if (aRows.length === 0) fail("A's Activity should have rows");
  for (const r of aRows) {
    if (!/^(just now|\d+ min ago)$/.test(r.when)) fail(`row time should be relative, got ${JSON.stringify(r)}`);
    if (Number.isNaN(Date.parse(r.dt))) fail(`row datetime should parse, got ${JSON.stringify(r)}`);
  }
  console.log(`✓ ${aRows.length} rows show relative times ("${aRows[0].when}")`);

  // 8b. Keyboard: a card row is a focusable button (Enter opens the card);
  // Escape closes the panel and returns focus to the toggle, Enter reopens it.
  const rowBtn = a.locator('.activity .event-row[data-kind="card.create"] .event-open').first();
  if ((await rowBtn.count()) !== 1) fail("card rows in the Activity panel should contain a .event-open button");
  await rowBtn.focus();
  await a.keyboard.press("Enter");
  await a.waitForSelector(".drawer .detail-title", { timeout: 8000 });
  const drawerTitle = await a.locator(".drawer .detail-title").inputValue();
  if (drawerTitle !== "alpha-renamed") fail(`Enter on the alpha row should open alpha-renamed, got ${JSON.stringify(drawerTitle)}`);
  await a.locator(".drawer-close").click();
  await a.waitForSelector(".drawer", { state: "detached", timeout: 8000 });
  await a.keyboard.press("Escape");
  await a.waitForSelector(".activity", { state: "detached", timeout: 5000 });
  const afterEsc = await a.evaluate(() => ({
    focused: document.activeElement?.classList.contains("activity-toggle"),
    expanded: document.querySelector(".activity-toggle").getAttribute("aria-expanded"),
  }));
  if (!afterEsc.focused || afterEsc.expanded !== "false") fail(`Escape should close the panel and refocus the toggle, got ${JSON.stringify(afterEsc)}`);
  await a.keyboard.press("Enter");
  await a.waitForSelector(".activity", { timeout: 5000 });
  console.log("✓ keyboard: Enter on a row opens the card; Escape closes the panel; Enter on the toggle reopens it");

  // 9. An events/* change reaches B's Activity without re-rendering B's board.
  const n0 = await b.evaluate(() => window.riftpipe.boardRefreshes());
  await a.evaluate(() => window.riftpipe.logEvent("test.ping", { n: 1 }));
  if (!(await until(async () => (await rows(b, ".activity")).some((r) => r.kind === "test.ping"), 15000))) {
    fail("B's Activity should show A's test.ping");
  }
  await wait(1000);
  const n1 = await b.evaluate(() => window.riftpipe.boardRefreshes());
  if (n1 !== n0) fail(`an events/* change must not refresh the board: boardRefreshes ${n0} → ${n1}`);
  console.log(`✓ test.ping reached B's Activity; board refreshes unchanged (${n0})`);

  // 9b. Malformed lines in a synced log (any peer can write events/* on an
  // open board) are dropped; the history view keeps rendering live.
  await a.evaluate(() => window.riftpipe.writeFile("events/zz-malformed.jsonl", 'null\n{}\n{"kind":1}\n[1]\n"str"\n{"ts":"t","device":7,"kind":"k"}\n'));
  if (!(await until(async () => (await b.evaluate(() => window.riftpipe.listDir("events"))).includes("zz-malformed.jsonl"), 15000))) {
    fail("B should receive the malformed log file");
  }
  await a.evaluate(() => window.riftpipe.logEvent("test.after-malformed", {}));
  if (!(await until(async () => (await rows(b, ".activity")).some((r) => r.kind === "test.after-malformed"), 15000))) {
    fail("B's Activity should keep updating after malformed event lines arrive");
  }
  if ((await rows(b, ".activity")).some((r) => !r.kind || r.kind === "k")) fail("malformed lines must not render as rows");
  console.log("✓ malformed event lines dropped; B's Activity still live");

  // 10. Sync events are hidden until toggled on.
  if ((await rows(b, ".activity")).some((r) => r.kind === "mesh.merge")) fail("mesh.merge rows should be hidden by default");
  await b.locator(".activity .activity-sync-toggle").click();
  if (!(await until(async () => (await rows(b, ".activity")).some((r) => r.kind === "mesh.merge")))) {
    fail("B's Activity should show mesh.merge rows once 'Show sync events' is on");
  }
  console.log("✓ mesh.merge rows hidden by default, shown with the toggle");

  // 11. 120 concurrent appends: none lost, the log rotates, segments sync.
  const burstStart = Date.now();
  await a.evaluate(() =>
    Promise.all(Array.from({ length: 120 }, (_, i) => window.riftpipe.logEvent("test.bulk", { i, pad: "x".repeat(200) }))));
  console.log(`  (info) 120 appends took ${((Date.now() - burstStart) / 1000).toFixed(1)} s on A`);
  const bulk = (await ev(a)).filter((e) => e.kind === "test.bulk");
  if (bulk.length !== 120) fail(`A should hold all 120 concurrent appends, got ${bulk.length}`);
  if (new Set(bulk.map((e) => e.i)).size !== 120) fail("A's 120 appends should have 120 distinct i");
  const names = await a.evaluate(() => window.riftpipe.listDir("events"));
  const segRe = new RegExp(`^${aId}\\.\\d{6}\\.jsonl$`);
  if (!names.includes(`${aId}.jsonl`)) fail(`events/ should hold the active log ${aId}.jsonl, got ${JSON.stringify(names)}`);
  const segs = names.filter((n) => segRe.test(n));
  if (segs.length < 1) fail(`events/ should hold at least one rotated segment, got ${JSON.stringify(names)}`);
  const bBulkCount = async () => (await ev(b)).filter((e) => e.kind === "test.bulk").length;
  // No further append: whatever the burst dropped (the active log's last
  // version, a rotated segment), periodic anti-entropy Hellos deliver it, and
  // the segments converge byte-for-byte.
  const aSegText = await a.evaluate(
    (ss) => Promise.all(ss.map((s) => window.riftpipe.readFile(`events/${s}`))), segs);
  const segsMatch = async () => {
    const bSegText = await b.evaluate(
      (ss) => Promise.all(ss.map((s) => window.riftpipe.readFile(`events/${s}`))), segs);
    return bSegText.every((t, k) => t === aSegText[k]);
  };
  const t0 = Date.now();
  const bConverged = await until(async () =>
    (await bBulkCount()) === 120 && (await segsMatch()) ? true : null, 30000);
  if (!bConverged) {
    const have = new Set((await ev(b)).filter((e) => e.kind === "test.bulk").map((e) => e.i));
    const missing = Array.from({ length: 120 }, (_, i) => i).filter((i) => !have.has(i));
    const bNames = await b.evaluate(() => window.riftpipe.listDir("events"));
    fail(`B should receive all 120 bulk events and A's segments, got ${have.size}; missing i=${JSON.stringify(missing)}; A segments ${JSON.stringify(segs)}; B events/ ${JSON.stringify(bNames)}`);
  }
  console.log(`  (info) B converged ${((Date.now() - t0) / 1000).toFixed(1)} s after the burst; meshStats A`, await a.evaluate(() => window.riftpipe.meshStats()),
    "B", await b.evaluate(() => window.riftpipe.meshStats()));
  console.log(`✓ 120 concurrent appends kept; ${segs.length} segment(s) rotated; all 120 reached B and its segments match A's byte-for-byte`);

  // 12. Claimed board: the log is sealed like content.
  await a.locator(".lock-btn").click();
  const claimed = await waitState(a, (s) => s.locked && s.isAuthor && s.canRead);
  if (!(claimed.locked && claimed.isAuthor && claimed.canRead)) fail(`A should own the claimed board, got ${JSON.stringify(claimed)}`);
  await addCard(a, "after-claim");
  await a.evaluate(() => window.riftpipe.logEvent("test.secret", {}));
  const c = await joinClaimed(browser, ticket);
  const cId = (await authState(c)).device;
  // Positive connectivity first, so the absence checks below can't pass just
  // because nothing synced: C must have received A's claim over the mesh.
  const cState = await waitState(c, (s) => s.locked && !s.authorized && !s.canRead, 15000);
  if (!(cState.locked && !cState.authorized && !cState.canRead)) {
    fail(`late joiner C should see the board claimed (no access) — proves it reached the mesh; got ${JSON.stringify(cState)}`);
  }
  const bState = await waitState(b, (s) => s.locked && !s.canRead);
  if (!(bState.locked && !bState.canRead)) fail(`unapproved B should see the board claimed with no read key, got ${JSON.stringify(bState)}`);
  await wait(3000);
  const cEvents = await ev(c);
  if (cEvents.some((e) => e.device === aId)) fail(`late joiner C must read none of A's events, got ${JSON.stringify(cEvents.filter((e) => e.device === aId).slice(0, 3))}`);
  if (cEvents.some((e) => e.title === "after-claim")) fail("late joiner C must not read the after-claim card.create");
  await c.locator(".activity-toggle").click();
  await c.waitForSelector(".activity", { timeout: 5000 });
  await wait(500);
  if ((await rows(c, ".activity")).some((r) => r.who.includes(aShort))) fail("C's Activity must show no rows from A");
  const bEvents = await ev(b);
  if (bEvents.some((e) => e.kind === "test.secret")) fail("unapproved B must not read A's post-claim test.secret");
  if (bEvents.some((e) => e.title === "after-claim")) fail("unapproved B must not read A's post-claim card.create");
  if (!bEvents.some((e) => e.device === aId && e.title === "alpha")) fail("B should still hold A's pre-claim events (it synced before the claim)");
  console.log(`✓ sealed: claimed board reached C and B, yet C sees 0 of A's events (${cEvents.length} total); unapproved B sees nothing post-claim`);

  // Control: once A approves C, the same sealed log opens for C — the absence
  // above was the seal, not a missing connection.
  await c.locator(".ask-btn").click();
  const approveC = a.locator(".req", { hasText: cId.slice(0, 8) }).locator(".approve-btn");
  await approveC.waitFor({ timeout: 15000 });
  await approveC.click();
  const cOpen = await until(async () => {
    const evs = await ev(c);
    return evs.some((e) => e.device === aId && e.kind === "test.secret") && evs.some((e) => e.title === "after-claim");
  }, 20000);
  if (!cOpen) fail(`approved C should read A's sealed post-claim events, got kinds ${JSON.stringify([...new Set((await ev(c)).map((e) => e.kind))])}`);
  if (!(await until(async () => (await rows(c, ".activity")).some((r) => r.who.includes(aShort) && r.what === "created “after-claim” in Todo"), 10000))) {
    fail("approved C's Activity should show A's after-claim card");
  }
  console.log("✓ control: approved C reads A's sealed events and sees them in its Activity");

  console.log("\nPASS — history view: live per-card + board activity, coalesced edits, segment rotation, no board re-render, sealed on claimed boards");
} finally {
  await browser.close();
}
