// Column edits e2e (columnEdit.ts): + Add column puts the new one before Done; a taken name is refused;
// Rename moves the column's cards along, and a card left in the old column shows in the first one, marked;
// dragging a title and the menu's Move right/left reorder; Remove only when empty, never the Done column;
// Esc closes the menu. Each rewrites board.md's - lines and shows in Activity; the All view offers none of it.
import { launchBrowser, openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8190";
const TIMEOUT = 20000;
const base = `http://127.0.0.1:${PORT}/`;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const browser = await launchBrowser({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  const answers = [];
  const alerts = [];
  p.on("dialog", (d) => {
    if (d.type() === "prompt") return d.accept(answers.shift() ?? "");
    if (d.type() === "alert") alerts.push(d.message());
    return d.accept();
  });

  const column = (name) => p.locator(`section.column[data-column="${name}"]`);
  const colNames = () => p.$$eval("main.columns .column-title", (els) => els.map((e) => e.textContent?.trim()));
  const waitColumns = async (want, what) => {
    const w = JSON.stringify(want);
    await p.waitForFunction((w) => JSON.stringify([...document.querySelectorAll("main.columns .column-title")].map((e) => e.textContent?.trim())) === w, w, { timeout: TIMEOUT })
      .catch(async () => fail(`${what}: columns ${JSON.stringify(await colNames())}, want ${w}`));
  };
  const boardMd = () => p.evaluate(() => window.riftpipe.readFile("board.md"));
  const mdIs = async (want, what) => { const md = await boardMd(); if (md !== want) fail(`${what}: board.md = ${JSON.stringify(md)}, want ${JSON.stringify(want)}`); };
  const menu = async (col, action) => { await column(col).locator(".column-menu summary").click(); await column(col).locator(`.${action}`).click(); };
  /** Run `act` and wait for the alert it shows, matching `re`. */
  const expectAlert = async (re, what, act) => {
    const shown = p.waitForEvent("dialog", { predicate: (d) => d.type() === "alert" && re.test(d.message()), timeout: TIMEOUT });
    await act();
    await shown.catch(() => fail(`${what}: no alert matching ${re}; alerts ${JSON.stringify(alerts)}`));
  };

  await p.goto(base, { waitUntil: "load" });
  await openBoard(p);
  const slug = new URL(p.url()).searchParams.get("b");
  await waitColumns(["Todo", "Doing", "Done"], "a new board");

  await p.locator(".column-filter summary").click();
  const filterAlign = await p.locator(".column-filter-list").evaluate((el) =>
    Math.abs(el.getBoundingClientRect().left - el.closest("details").getBoundingClientRect().left)
  );
  if (filterAlign >= 1) fail(`the Columns checklist should hug its summary's left edge: ${filterAlign}px off`);
  await p.keyboard.press("Escape");

  answers.push("Review");
  await p.locator(".add-column-btn").click();
  await waitColumns(["Todo", "Doing", "Review", "Done"], "after + Add column");
  await mdIs("# My Board\n\n- Todo\n- Doing\n- Review\n- Done\n", "after + Add column");
  console.log("✓ + Add column puts the new column before Done, in board.md");

  answers.push("review");
  await expectAlert(/there is already a column “Review”/, "a taken name", () => p.locator(".add-column-btn").click());
  if (JSON.stringify(await colNames()) !== JSON.stringify(["Todo", "Doing", "Review", "Done"])) {
    fail(`a taken name should change nothing: columns ${JSON.stringify(await colNames())}`);
  }
  console.log("✓ a name already taken (any case) is refused");

  const add = column("Doing").locator(".add-card input");
  await add.fill("Busy card");
  await add.press("Enter");
  await column("Doing").locator(".card", { hasText: "Busy card" }).waitFor({ timeout: TIMEOUT });
  const [id] = await p.evaluate(() => window.riftpipe.listDir("tickets"));
  answers.push("In progress");
  await menu("Doing", "column-rename");
  await waitColumns(["Todo", "In progress", "Review", "Done"], "after Rename");
  await column("In progress").locator(".card", { hasText: "Busy card" }).waitFor({ timeout: TIMEOUT });
  if (!(await p.evaluate((id) => window.riftpipe.readFile(`tickets/${id}/row.toml`), id))?.includes('column = "In progress"')) {
    fail("Rename should move the card's row.toml to the new column");
  }
  await mdIs("# My Board\n\n- Todo\n- In progress\n- Review\n- Done\n", "after Rename");
  console.log("✓ Rename renames the column and moves its cards along");

  // A card another device put in Doing before the rename reached it: its row still says Doing.
  await p.evaluate(async () => {
    await window.riftpipe.writeFile("tickets/tk_lostcol1/row.toml", 'column = "Doing"\ndone = false\nposition = 1\n');
    await window.riftpipe.writeFile("tickets/tk_lostcol1/card.md", "# Late card\n");
  });
  const lost = column("Todo").locator(".card", { hasText: "Late card" });
  await lost.waitFor({ timeout: TIMEOUT }).catch(() => fail("a card in a column the board lacks should show in the first column"));
  if ((await lost.locator(".lost-column").textContent())?.trim() !== "column “Doing” no longer exists") {
    fail(`the lost card's marker = ${JSON.stringify(await lost.locator(".lost-column").textContent())}`);
  }
  await lost.dragTo(column("In progress"));
  await column("In progress").locator(".card", { hasText: "Late card" }).waitFor({ timeout: TIMEOUT });
  if (!(await p.evaluate(() => window.riftpipe.readFile("tickets/tk_lostcol1/row.toml")))?.includes('column = "In progress"')) {
    fail("moving the lost card should write its new column");
  }
  if ((await column("In progress").locator(".card", { hasText: "Late card" }).locator(".lost-column").count()) !== 0) fail("a moved card has no marker");
  console.log("✓ a card left in a gone column shows in the first column, marked, and can be moved");

  await column("Review").locator(".column-title").dragTo(column("Todo"));
  await waitColumns(["Review", "Todo", "In progress", "Done"], "after dragging Review onto Todo");
  await mdIs("# My Board\n\n- Review\n- Todo\n- In progress\n- Done\n", "after the drag");
  await menu("Review", "column-right");
  await waitColumns(["Todo", "Review", "In progress", "Done"], "after Move right");
  await mdIs("# My Board\n\n- Todo\n- Review\n- In progress\n- Done\n", "after Move right");
  await menu("In progress", "column-left");
  await waitColumns(["Todo", "In progress", "Review", "Done"], "after Move left");
  await mdIs("# My Board\n\n- Todo\n- In progress\n- Review\n- Done\n", "after Move left");
  console.log("✓ dragging a column's title, Move right and Move left reorder the columns");

  await column("In progress").locator(".column-menu summary").click();
  const menuAlign = await column("In progress").locator(".column-menu-list").evaluate((el) =>
    Math.abs(el.getBoundingClientRect().right - el.closest("details").getBoundingClientRect().right)
  );
  if (menuAlign >= 1) fail(`the column action menu should hug its summary's right edge: ${menuAlign}px off`);
  if (!(await column("In progress").locator(".column-remove").isDisabled())) fail("a column with a card can't be removed");
  await p.keyboard.press("Escape");
  const escaped = await column("In progress").locator(".column-menu").evaluate((d) => ({ open: d.open, focus: document.activeElement === d.querySelector("summary") }));
  if (escaped.open || !escaped.focus) fail(`Esc should close the column menu and focus its ⋯: ${JSON.stringify(escaped)}`);
  await menu("Review", "column-remove");
  await waitColumns(["Todo", "In progress", "Done"], "after Remove");
  await mdIs("# My Board\n\n- Todo\n- In progress\n- Done\n", "after Remove");
  // The empty Done column: removing it would make In progress the Done column, so it is refused.
  await expectAlert(/would make “In progress” the Done column instead of “Done”/, "removing Done", () => menu("Done", "column-remove"));
  await waitColumns(["Todo", "In progress", "Done"], "after removing Done was refused");
  await mdIs("# My Board\n\n- Todo\n- In progress\n- Done\n", "after removing Done was refused");
  console.log("✓ Remove only for an empty column, never the Done column; Esc closes the menu");

  await p.locator(".activity-toggle").click();
  await p.waitForSelector(".activity .event-what", { timeout: TIMEOUT });
  for (const t of ["added the column “Review”", "renamed the column “Doing” to “In progress”", "removed the column “Review”"]) {
    await p.waitForFunction((t) => [...document.querySelectorAll(".activity .event-what")].some((e) => e.textContent?.includes(t)), t, { timeout: TIMEOUT }).catch(() => fail(`Activity misses “${t}”`));
  }
  await p.locator(".activity-toggle").click();
  console.log("✓ the column edits show in Activity");

  await p.goto(base + "?view=all", { waitUntil: "load" });
  await p.locator("main.columns .column-title", { hasText: "In progress" }).waitFor({ timeout: TIMEOUT });
  if ((await p.locator(".add-column-btn, .column-menu").count()) > 0) fail("the All view offers no column edits");
  await p.goto(`${base}?b=${slug}`, { waitUntil: "load" });
  await openBoard(p);
  await waitColumns(["Todo", "In progress", "Done"], "after a reload");
  console.log("✓ none in the All view; the board keeps its columns");

  console.log("\nPASS — column edits work");
} finally {
  await browser.close();
}
