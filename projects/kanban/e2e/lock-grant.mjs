// End-to-end test of the "claim = authorship" + ask/approve auth UI over the
// real sealed mesh.
//
// Flow:
//   1. Window A hosts an empty board (unlocked). Its auth bar shows a Claim
//      button; anyone can edit.
//   2. Window B joins A's share link. While unlocked, B can add a card and it
//      syncs to A (open edit).
//   3. A clicks "Claim board" → A becomes the author. B, un-authorized, drops
//      to "no access"; a card B writes now must NOT appear on A, and a card A
//      writes now must NOT reach B.
//   4. B clicks "Ask for edit access" → the request appears in A's inbox. A
//      clicks "Approve". B returns to "you can edit"; a card B writes now DOES
//      appear on A.
//
// Run: node e2e/lock-grant.mjs   (needs `./run.sh serve` on PORT, default 8140)
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8140";
const base = `http://127.0.0.1:${PORT}/`;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const wait = (ms) => new Promise((r) => setTimeout(r, ms));

// Poll until the board on `page` contains a card titled `title`.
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
// The synced tree (not the UI — a non-member's board hides its cards): is there a card
// titled `title`? / write a card through the lib (a non-member's UI has no add-card).
const libCardId = (page, title) =>
  page.evaluate(async (t) => {
    for (const id of await window.riftpipe.listDir("my-board/tickets")) {
      const md = await window.riftpipe.readFile(`my-board/tickets/${id}/card.md`);
      if (md !== null && md.split("\n")[0].replace(/^#\s*/, "").trim() === t) return id;
    }
    return null;
  }, title);
const libHasCard = async (page, title) => (await libCardId(page, title)) !== null;
const libAddCard = (page, title) =>
  page.evaluate(async (t) => {
    const id = `tk_lib${Math.random().toString(36).slice(2, 8)}`;
    await window.riftpipe.writeFile(`my-board/tickets/${id}/card.md`, `# ${t}\n`);
    await window.riftpipe.writeFile(`my-board/tickets/${id}/meta.toml`, 'column = "Todo"\nposition = 9\ndone = false\n');
  }, title);
const authState = (page) => page.evaluate(() => window.riftpipe.authState());

const browser = await chromium.launch({ headless: true });
try {
  const a = await (await browser.newContext()).newPage();
  await a.goto(base, { waitUntil: "load" });
  await openBoard(a, { timeout: 20000 });
  await a.waitForFunction(() => location.hash.length > 1, { timeout: 40000 });
  const ticket = await a.evaluate(() => location.hash.slice(1));
  console.log(`A hosting (${ticket.length}-char ticket)`);

  const b = await (await browser.newContext()).newPage();
  await b.goto(base + "#" + ticket, { waitUntil: "load" });
  await openBoard(b, { timeout: 20000 });
  await wait(1500);
  const bId = (await authState(b)).device;
  console.log(`B joined (device ${bId.slice(0, 10)}…)`);

  // 1. Both start unlocked — Lock button visible on A.
  if ((await authState(a)).locked) fail("A should start unlocked");
  if (!(await a.locator(".lock-btn").isVisible())) fail("A should show a Lock button while unlocked");

  // 2. Open edit: B → A while unlocked.
  await addCard(b, "open-edit");
  if (!(await waitCard(a, "open-edit"))) fail("unlocked: B's card should sync to A");
  console.log("✓ unlocked: B's edit synced to A");

  // 3. A claims → becomes author; B drops to no access.
  await a.locator(".lock-btn").click();
  await wait(2500);
  const aState = await authState(a);
  if (!aState.locked || !aState.isAuthor) fail(`A should be claimed author, got ${JSON.stringify(aState)}`);
  console.log("✓ A claimed the board and is the author");

  const bState = await authState(b);
  if (!bState.locked) fail("B should observe the board is now claimed");
  if (bState.authorized) fail("B should be un-authorized right after A claims");
  await b.waitForSelector(".auth-status.no-access", { timeout: 5000 });
  console.log("✓ B dropped to no access after claim");

  await addCard(a, "owner-only");
  await wait(3000);
  if (await libHasCard(b, "owner-only")) fail("claimed: un-approved B must NOT read the owner's new card");
  console.log("✓ claimed: B cannot read the owner's new card");

  // B's write must be rejected by A now.
  await libAddCard(b, "blocked-write"); // the UI hides add-card from a non-member
  await wait(3000);
  if (await hasCard(a, "blocked-write")) fail("claimed: un-granted B's card must NOT reach A");
  console.log("✓ claimed: un-granted B's write was rejected by A");

  // 4. B asks for access → shows up in A's inbox → A approves.
  await b.locator(".ask-btn").click();
  await wait(500);
  if (!(await authState(b)).requested) fail("B should be in 'requested' state after asking");
  await b.waitForSelector(".auth-hint:has-text('access requested')", { timeout: 5000 });
  console.log("✓ B asked for access (waiting state shown)");

  // A's inbox should surface B's request (by device id) — approve it.
  const approveBtn = a.locator(".req", { hasText: bId.slice(0, 8) }).locator(".approve-btn");
  await approveBtn.waitFor({ timeout: 8000 });
  console.log("✓ B's request appeared in A's approval inbox");
  await approveBtn.click();
  await wait(2500);
  const bAfter = await authState(b);
  if (!bAfter.authorized) fail(`B should be authorized after approval, got ${JSON.stringify(bAfter)}`);
  await b.waitForSelector(".auth-status.editor", { timeout: 5000 });
  console.log("✓ B authorized after approval");

  if (!(await waitCard(b, "owner-only", 10000))) fail("approved: B should now read the owner's card (wrapped into the epoch)");
  console.log("✓ approved: B reads content sealed before its approval");

  await addCard(b, "granted-write");
  if (!(await waitCard(a, "granted-write"))) fail("granted: B's card should now sync to A");
  console.log("✓ granted: B's write synced to A");

  console.log("\nPASS — claim=authorship + ask/approve flow works end to end over the mesh, with reads gated until approval");
} finally {
  await browser.close();
}
