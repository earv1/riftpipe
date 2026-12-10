// Tab title Review count and the changed-since-you-looked dot e2e (seen.ts): the tab title shows
// how many cards sit in a Review column; a card another device changed since this device last
// opened it gets a dot until it's opened; this device's own edits and pre-first-visit history never
// set it; "seen" survives a reload (localStorage, per device, per board).
import { launchBrowser, openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8186";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const browser = await launchBrowser({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => d.accept());
  const column = (name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
  const tile = (title) => p.locator(".card", { has: p.locator(".title", { hasText: title }) });
  const dot = (title) => tile(title).locator(".changed-dot");
  const DEVICE = "feedface".repeat(8);
  const DAY = 86_400_000;
  const lines = [];
  /** Append events from another device (rewrites its whole log file, like subtasks.mjs step 9). */
  const peerEvents = (evs) => { lines.push(...evs.map((e) => JSON.stringify({ device: DEVICE, ...e }))); return p.evaluate(([d, text]) => window.riftpipe.writeFile(`events/${d}.jsonl`, text), [DEVICE, lines.join("\n") + "\n"]); };
  const card = (id, title, column) => p.evaluate(async ([id, title, column]) => {
    await window.riftpipe.writeFile(`tickets/${id}/card.md`, `# ${title}\n`);
    await window.riftpipe.writeFile(`tickets/${id}/row.toml`, `column = "${column}"\ndone = ${column === "Done"}\nposition = 1\n`);
  }, [id, title, column]);
  const title = (want, what) => p.waitForFunction((w) => document.title === w, want, { timeout: TIMEOUT }).catch(async () => fail(`${what}: tab title ${JSON.stringify(await p.title())}, want ${JSON.stringify(want)}`));
  const noDot = async (t, what) => { if (await dot(t).count()) fail(`${what}: “${t}” has a changed dot`); };

  await p.goto(base, { waitUntil: "load" });
  await openBoard(p);
  await title("My Board", "a board with no Review column");

  await p.evaluate(() => window.riftpipe.writeFile("board.md", "# My Board\n\n- Todo\n- Doing\n- Review\n- Done\n"));
  await card("tk_seen0001", "Review one", "Review");
  await card("tk_seen0002", "Review two", "Review");
  await card("tk_seen0003", "Watched card", "Todo");
  await card("tk_seen0004", "Quiet card", "Todo");
  await title("(2) My Board", "two cards in Review");
  await p.evaluate(() => window.riftpipe.writeFile("tickets/tk_seen0002/row.toml", 'column = "Done"\ndone = true\nposition = 1\n'));
  await title("(1) My Board", "one left in Review");
  console.log("✓ the tab title counts the cards in Review");

  await peerEvents(["tk_seen0001", "tk_seen0002", "tk_seen0003", "tk_seen0004"].map((id) => ({ ts: new Date(Date.now() - 5.5 * DAY).toISOString(), kind: "card.create", id, column: "Todo", title: id })));
  await tile("Quiet card").locator(".stale").waitFor({ timeout: TIMEOUT });
  await noDot("Review one", "changes from before the first visit");
  await noDot("Review two", "changes from before the first visit");
  await noDot("Watched card", "changes from before the first visit");
  await noDot("Quiet card", "changes from before the first visit");
  console.log("✓ no dot for changes from before this device's first visit");

  await peerEvents([{ ts: new Date().toISOString(), kind: "card.edit", id: "tk_seen0003", field: "title", value: "Watched card" }]);
  await dot("Watched card").waitFor({ timeout: TIMEOUT });
  const label = await dot("Watched card").getAttribute("aria-label");
  if (label !== "Changed since you last opened it") fail(`changed-dot aria-label ${JSON.stringify(label)}`);
  await noDot("Quiet card", "an unchanged card");
  console.log("✓ a card another device changed gets a dot");

  await tile("Watched card").locator(".title").click();
  await p.waitForSelector(".drawer", { timeout: TIMEOUT });
  await p.keyboard.press("Escape");
  await p.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  await dot("Watched card").waitFor({ state: "detached", timeout: TIMEOUT });
  console.log("✓ opening the card clears its dot");

  await p.reload();
  await openBoard(p);
  await tile("Quiet card").locator(".stale").waitFor({ timeout: TIMEOUT });
  await noDot("Watched card", "after a reload");
  if (!(await p.evaluate(() => Object.keys(localStorage).some((k) => k.startsWith("riftboard:seen:"))))) fail("localStorage should hold a riftboard:seen: entry");
  await title("(1) My Board", "after a reload");
  console.log("✓ seen survives a reload (this device's localStorage)");

  await column("Todo").locator(".add-card input").fill("My own card");
  await p.keyboard.press("Enter");
  await tile("My own card").waitFor({ timeout: TIMEOUT });

  await peerEvents([{ ts: new Date().toISOString(), kind: "comment.add", id: "tk_seen0004", comment: "x" }]);
  await dot("Quiet card").waitFor({ timeout: TIMEOUT });
  console.log("✓ a later change on another card still shows");
  // The dot above means the history was reread after this device's own card.create went in.
  await noDot("My own card", "this device's own new card");
  console.log("✓ this device's own changes get no dot");

  console.log("\nPASS — tab title and changed dots work");
} finally {
  await browser.close();
}
