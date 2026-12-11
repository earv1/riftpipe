// The host has real columns but is offline until two fresh joiners have synced
// with each other. Their agreement must not make the fallback columns editable.
import assert from "node:assert/strict";
import { launchBrowser, openBoard } from "./boards.mjs";

const url = new URL(`http://127.0.0.1:${process.env.PORT || 8131}/`);
url.searchParams.set("discovery", "both");
if (process.env.RIFTPIPE_IROH_PKARR) url.searchParams.set("pkarr", process.env.RIFTPIPE_IROH_PKARR);
const boardMd = "# My Board\n\n- Backlog\n- Done\n";
const seedId = "tk_seed0001";
const browser = await launchBrowser();
try {
  const owner = await browser.newContext();
  let host = await owner.newPage();
  await host.goto(url.href);
  await openBoard(host);
  await host.evaluate((md) => globalThis.riftpipe.writeFile("board.md", md), boardMd);
  await host.waitForFunction(() => parseInt(globalThis.riftpipe.boardLink()?.slice(128, 130) ?? "0", 16) > 0);
  const ticket = await host.evaluate(() => globalThis.riftpipe.boardLink());
  await host.close(); // retain this owner's identity and OPFS, but no peer can fetch its board.md yet

  const joinUrl = `${url.href}#${ticket}`;
  const a = await (await browser.newContext()).newPage();
  // With the ticket host offline, let A publish first so B's initial resolve
  // discovers A rather than both joiners looking up an empty board record.
  await Promise.all([
    a.waitForEvent("console", { predicate: (msg) => msg.text().startsWith("[rendezvous] published board record"), timeout: 30000 }),
    a.goto(joinUrl),
  ]);
  const b = await (await browser.newContext()).newPage();
  await b.goto(joinUrl);
  for (const pg of [a, b]) {
    // The JS bridge is registered before WASM initializes. Use the rendered
    // board as the boot barrier without requiring its add form to be enabled.
    await pg.waitForSelector('section[data-column="Done"]');
    await pg.waitForFunction(() => globalThis.riftpipe.meshStatus().peers === 1 && globalThis.riftpipe.meshStats().aeSent >= 2, null, { timeout: 60000 });
  }
  await a.evaluate(async (id) => {
    await globalThis.riftpipe.writeFile(`tickets/${id}/card.md`, "# Early card\n");
    await globalThis.riftpipe.writeFile(`tickets/${id}/row.toml`, 'column = "Done"\ndone = true\nposition = 1\n');
  }, seedId);
  await b.waitForSelector('section[data-column="Done"] .card .title-link:text("Early card")');
  for (const pg of [a, b]) {
    assert.equal(await pg.locator(".add-card input").count(), 0, "a joiner's Hello cannot enable Add card");
    assert.equal(await pg.evaluate(() => globalThis.riftpipe.meshCaughtUpTopic()), undefined, "no host confirmation yet");
    assert.equal(await pg.locator(".board-columns-syncing").textContent(), "Connect to the board's host to add cards");
  }
  console.log("PASS: peer-only catch-up leaves both fresh joiners unable to add");

  const earlyCard = b.locator('section[data-column="Done"] .card .title-link', { hasText: "Early card" });
  await earlyCard.press("[");
  const movedCard = b.locator('section[data-column="Doing"] .card .title-link', { hasText: "Early card" });
  const stillInDone = "the [ shortcut cannot move a card while columns are syncing";
  await assert.rejects(movedCard.waitFor({ state: "visible", timeout: 2500 }), { name: "TimeoutError" }, stillInDone);
  const row = await b.evaluate((id) => globalThis.riftpipe.readFile(`tickets/${id}/row.toml`), seedId);
  assert.match(row, /^column\s*=\s*"Done"$/m, stillInDone);
  console.log("PASS: column move shortcut waits for real columns");

  // Reopen the original host on the same topic. Its real columns now arrive.
  host = await owner.newPage();
  await host.goto(url.href);
  await openBoard(host);
  for (const pg of [a, b]) {
    await pg.waitForSelector('section[data-column="Backlog"] .add-card input');
    assert.equal(await pg.locator('section[data-column="Todo"] .add-card input').count(), 0);
  }
  const input = b.locator('section[data-column="Backlog"] .add-card input');
  await input.fill("After host sync");
  await input.press("Enter");
  await a.waitForSelector('section[data-column="Backlog"] .card .title-link:text("After host sync")');
  console.log("PASS: host board.md enables Add card in Backlog on both joiners");
} finally {
  await browser.close();
}
