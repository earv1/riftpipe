// Keyboard shortcuts e2e (shortcuts.ts): n starts a card in Todo, arrows move focus between
// cards, [ / ] move the focused card a column and keep focus on it, Enter opens the focused
// card, ? (or the top bar's ? button) shows the help, Esc closes it; none of this fires while
// typing in a field or with a card or dialog open. `/` still focuses the search (its own handler).
// "A key did nothing" is checked from the last keydown as the window saw it after the board's
// handlers: it reached the window and no shortcut prevented its default (one that ran always does).
import { launchBrowser, openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8188";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const browser = await launchBrowser({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => d.accept());
  const column = (name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
  const tile = (title) => p.locator(".card", { has: p.locator(".title", { hasText: title }) });
  const card = (id, title, column, position) => p.evaluate(async ([id, title, column, position]) => {
    await window.riftpipe.writeFile(`tickets/${id}/card.md`, `# ${title}\n`);
    await window.riftpipe.writeFile(`tickets/${id}/row.toml`, `column = "${column}"\ndone = ${column === "Done"}\nposition = ${position}\n`);
  }, [id, title, column, position]);
  const focused = () => p.evaluate(() => {
    const a = document.activeElement;
    return { title: a?.closest("article.card")?.querySelector(".title")?.textContent?.trim() ?? null, column: a?.closest("section.column")?.getAttribute("data-column") ?? null };
  });
  const expectFocus = async (title, col, what) => {
    try {
      await p.waitForFunction(([t, c]) => { const a = document.activeElement; return a?.closest("article.card")?.querySelector(".title")?.textContent?.trim() === t && a?.closest("section.column")?.getAttribute("data-column") === c; }, [title, col], { timeout: TIMEOUT });
    } catch { fail(`${what}: focus on ${JSON.stringify(await focused())}, want “${title}” in ${col}`); }
  };
  const blur = () => p.evaluate(() => document.activeElement?.blur());
  const help = p.locator(".shortcuts-dialog");
  const search = p.locator(".board-search");
  const inColumn = (col, title) => column(col).locator(".card", { has: p.locator(".title", { hasText: title }) });
  /** Fail unless the last key pressed was `key` and no shortcut ran on it. */
  const expectIgnored = async (key, what) => {
    const k = await p.evaluate(() => window.__lastKey ?? null);
    if (k?.key !== key) fail(`${what}: ${key} never reached the window (last ${JSON.stringify(k)})`);
    if (k.prevented) fail(`${what}: ${key} ran a shortcut`);
  };

  await p.goto(base, { waitUntil: "load" });
  await openBoard(p);
  // Registered after the board's own window handlers, so it runs after them.
  await p.evaluate(() => window.addEventListener("keydown", (e) => { window.__lastKey = { key: e.key, prevented: e.defaultPrevented }; }));
  await card("tk_keys0001", "T1", "Todo", 1);
  await card("tk_keys0002", "T2", "Todo", 2);
  await card("tk_keys0003", "D1", "Doing", 1);
  await tile("T1").waitFor({ timeout: TIMEOUT });
  await tile("T2").waitFor({ timeout: TIMEOUT });
  await tile("D1").waitFor({ timeout: TIMEOUT });

  await blur();
  await p.keyboard.press("?");
  await help.waitFor({ timeout: TIMEOUT });
  const helpText = await help.textContent();
  if (!helpText?.includes("New card in Todo")) fail(`help is missing “New card in Todo”: ${JSON.stringify(helpText)}`);
  if (!helpText?.includes("Move the card one column right")) fail(`help is missing “Move the card one column right”: ${JSON.stringify(helpText)}`);
  await p.keyboard.press("Escape");
  await help.waitFor({ state: "detached", timeout: TIMEOUT });
  await p.locator(".shortcuts-btn").click();
  await help.waitFor({ timeout: TIMEOUT });
  await p.keyboard.press("?");
  await help.waitFor({ state: "detached", timeout: TIMEOUT });
  console.log("✓ ? and the ? button show the shortcuts; Esc and ? close them");

  await blur();
  await p.keyboard.press("n");
  const add = column("Todo").locator(".add-card input");
  if (!(await add.evaluate((e) => e === document.activeElement))) fail("n should focus the Todo add-card input");
  if ((await add.inputValue()) !== "") fail(`n should leave the add-card input empty, got ${JSON.stringify(await add.inputValue())}`);
  await p.keyboard.type("Via keyboard");
  await p.keyboard.press("Enter");
  await column("Todo").locator(".card", { has: p.locator(".title", { hasText: "Via keyboard" }) }).waitFor({ timeout: TIMEOUT });
  console.log("✓ n starts a card in Todo");

  await search.click();
  await p.keyboard.type("n[?");
  if ((await search.inputValue()) !== "n[?") fail(`typing in the search box should type, got ${JSON.stringify(await search.inputValue())}`);
  if (!(await search.evaluate((e) => e === document.activeElement))) fail("the search box should keep focus while typing");
  if (await help.count()) fail("keys typed in a field must not open the help");
  await search.fill("");
  await tile("T1").waitFor({ timeout: TIMEOUT });
  await tile("T2").waitFor({ timeout: TIMEOUT });
  await column("Todo").locator(".card", { has: p.locator(".title", { hasText: "Via keyboard" }) }).waitFor({ timeout: TIMEOUT });
  console.log("✓ keys typed in a field stay there");

  await blur();
  await p.keyboard.press("ArrowDown");
  await expectFocus("T1", "Todo", "the first ArrowDown");
  await p.keyboard.press("ArrowDown");
  await expectFocus("T2", "Todo", "the second ArrowDown");
  await p.keyboard.press("ArrowRight");
  await expectFocus("D1", "Doing", "ArrowRight into Doing");
  await p.keyboard.press("ArrowLeft");
  await expectFocus("T1", "Todo", "ArrowLeft back to Todo's row 0");
  await p.keyboard.press("ArrowUp");
  await expectFocus("T1", "Todo", "ArrowUp staying at the top");
  console.log("✓ arrow keys move between cards");

  await p.locator(".activity-toggle").click();
  await p.waitForFunction(() => document.activeElement?.matches(".activity"), null, { timeout: TIMEOUT }).catch(() => fail("opening the Activity panel should focus it"));
  await p.keyboard.press("ArrowDown");
  await expectIgnored("ArrowDown", "in the Activity panel");
  if (!(await p.evaluate(() => document.activeElement?.matches(".activity")))) fail("ArrowDown in the Activity panel must leave focus there (it scrolls)");
  await p.keyboard.press("Escape");
  await p.waitForSelector(".activity", { state: "detached", timeout: TIMEOUT });
  console.log("✓ arrow keys still scroll the Activity panel");

  await tile("T1").locator(".title-link").focus();
  await expectFocus("T1", "Todo", "focusing T1 again");
  await p.keyboard.press("?");
  await help.waitFor({ timeout: TIMEOUT });
  await p.keyboard.press("/");
  if (await search.evaluate((e) => e === document.activeElement)) fail("/ must not focus the search behind the open help");
  if (!(await help.count())) fail("/ must leave the help open");
  await p.keyboard.press("Escape");
  await help.waitFor({ state: "detached", timeout: TIMEOUT });
  await expectFocus("T1", "Todo", "closing the help gives focus back to the focused card");
  console.log("✓ / does nothing behind the help; closing it gives focus back to the focused card");

  await p.keyboard.press("]");
  await expectFocus("T1", "Doing", "] moves T1 into Doing");
  if (!(await column("Doing").locator(".card", { has: p.locator(".title", { hasText: "T1" }) }).count())) fail("Doing should hold T1 after ]");
  await p.keyboard.press("[");
  await expectFocus("T1", "Todo", "[ moves T1 back to Todo");
  await p.keyboard.press("[");
  await expectIgnored("[", "[ in the first column");
  if (!(await inColumn("Todo", "T1").count())) fail("T1 should stay in Todo: there is no column further left");
  console.log("✓ [ and ] move the focused card a column and keep focus on it");

  await p.keyboard.press("Enter");
  await p.waitForSelector(".drawer", { timeout: TIMEOUT });
  await p.waitForFunction(() => document.querySelector(".drawer .detail-title")?.value === "T1", { timeout: TIMEOUT }).catch(async () => fail(`the drawer should hold T1, holds ${JSON.stringify(await p.locator(".drawer .detail-title").inputValue().catch(() => null))}`));
  await p.keyboard.press("]");
  await expectIgnored("]", "] with the card open");
  await p.keyboard.press("Escape");
  await p.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  // With the card closed, ] moves it once: had the ] above moved it too, it would end in Done.
  await expectFocus("T1", "Todo", "closing the card gives focus back to it");
  await p.keyboard.press("]");
  await expectFocus("T1", "Doing", "] after closing the card");
  if (await inColumn("Done", "T1").count()) fail("] must not move the card while it's open");
  await p.keyboard.press("[");
  await expectFocus("T1", "Todo", "[ back to Todo");
  console.log("✓ Enter opens the focused card; shortcuts are off while it's open");

  await blur();
  await p.keyboard.press("/");
  if (!(await search.evaluate((e) => e === document.activeElement))) fail("/ should still focus the search box");
  await p.keyboard.press("Escape");
  console.log("✓ / still focuses the search");

  console.log("\nPASS — keyboard shortcuts work");
} finally {
  await browser.close();
}
