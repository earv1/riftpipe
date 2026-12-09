// Board search e2e: the search box narrows every column to the cards whose title, description
// or #tags match as you type, together with the tag filter; "no cards match" and Clear search;
// `/` focuses it (not while typing in a field), Esc clears it; a card synced in while a search
// is on shows up if it matches; the All view searches every board.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8182";
const base = `http://127.0.0.1:${PORT}/`;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const browser = await chromium.launch({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => d.accept());
  const column = (name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
  const titles = () => p.$$eval(".card .title", (els) => els.map((e) => e.textContent?.trim()).sort());
  /** Wait until the board shows exactly `want` (any order). */
  const shows = async (want, what) => {
    const w = JSON.stringify([...want].sort());
    try {
      await p.waitForFunction(
        (w) => JSON.stringify([...document.querySelectorAll(".card .title")].map((e) => e.textContent?.trim()).sort()) === w,
        w,
        { timeout: 8000 },
      );
    } catch {
      fail(`${what}: board shows ${JSON.stringify(await titles())}, want ${w}`);
    }
  };
  const status = () => p.locator(".board-search-status").textContent();
  const search = p.locator(".board-search");
  const write = (cards) => p.evaluate(async (cards) => {
    for (const [id, title, column, tags, description] of cards) {
      const tagLines = tags.map((t) => `tag-${t} = true\n`).join("");
      await window.riftpipe.writeFile(`tickets/${id}/row.toml`, `column = "${column}"\ndone = ${column === "Done"}\nposition = 1\n${tagLines}`);
      await window.riftpipe.writeFile(`tickets/${id}/card.md`, `# ${title}\n${description ? `\n${description}\n` : ""}`);
    }
  }, cards);

  await p.goto(base, { waitUntil: "load" });
  await openBoard(p);
  const ALL = ["Fix Login bug", "Share dialog loses focus", "Groom the backlog", "Release notes"];
  await write([
    ["tk_search01", "Fix Login bug", "Todo", ["bug"], "The session cookie expires early."],
    ["tk_search02", "Share dialog loses focus", "Doing", ["ui", "bug"], "Copy the link, then the dialog closes."],
    ["tk_search03", "Groom the backlog", "Todo", ["ungroomed"], "Read every card."],
    ["tk_search04", "Release notes", "Done", [], "Mention the login fix."],
  ]);
  await shows(ALL, "start");
  const label = await search.getAttribute("aria-label");
  if (!label || !/search cards/i.test(label)) fail(`the search box needs an accessible label, has ${JSON.stringify(label)}`);

  // Title, description and #tag matches, any case, across every column; every term must match.
  await search.fill("login");
  await shows(["Fix Login bug", "Release notes"], "“login” (a title and a description)");
  if ((await status()) !== "2 cards match “login”") fail(`status for “login” = ${JSON.stringify(await status())}`);
  await search.fill("COOKIE");
  await shows(["Fix Login bug"], "“COOKIE” (a description, any case)");
  await search.fill("#ui");
  await shows(["Share dialog loses focus"], "“#ui” (a tag)");
  await search.fill("dialog link");
  await shows(["Share dialog loses focus"], "“dialog link” (two terms)");
  await search.fill("login focus");
  await shows([], "“login focus” (no card has both)");
  console.log("✓ the search narrows every column by title, description and #tags as you type");

  // With the tag filter: both must match.
  await p.selectOption(".tag-filter", "bug");
  await search.fill("login");
  await shows(["Fix Login bug"], "“login” with #bug");
  if ((await status()) !== "1 card matches “login” with #bug") fail(`status with #bug = ${JSON.stringify(await status())}`);
  await p.selectOption(".tag-filter", "");
  await shows(["Fix Login bug", "Release notes"], "“login” after the tag filter is cleared");
  console.log("✓ the search works together with the tag filter");

  // No match: the status says so and Clear search brings every card back, focus in the box.
  await search.fill("nothing like this");
  await shows([], "no match");
  if ((await status()) !== "No cards match “nothing like this”") fail(`no-match status = ${JSON.stringify(await status())}`);
  await p.locator(".board-search-clear").click();
  await shows(ALL, "after Clear search");
  if (!(await search.evaluate((e) => e === document.activeElement))) fail("Clear search should leave focus in the search box");
  if ((await status()) !== "") fail(`status with no search = ${JSON.stringify(await status())}`);
  console.log("✓ “No cards match” and Clear search");

  // `/` focuses the box and isn't typed into it; Esc clears it.
  await search.blur();
  await p.keyboard.press("/");
  if (!(await search.evaluate((e) => e === document.activeElement))) fail("/ should focus the search box");
  await p.keyboard.type("groom");
  if ((await search.inputValue()) !== "groom") fail(`after / and typing, the box holds ${JSON.stringify(await search.inputValue())}`);
  await shows(["Groom the backlog"], "“groom” typed after /");
  await p.keyboard.press("Escape");
  if ((await search.inputValue()) !== "") fail("Esc should clear the search");
  await shows(ALL, "after Esc");
  console.log("✓ / focuses the search box, Esc clears it");

  // `/` in another field is typed, not stolen.
  const add = column("Todo").locator(".add-card input");
  await add.click();
  await p.keyboard.type("a/b");
  if ((await add.inputValue()) !== "a/b") fail(`/ in the add-card field: it holds ${JSON.stringify(await add.inputValue())}`);
  if (await search.evaluate((e) => e === document.activeElement)) fail("/ in another field must not move focus to the search");
  await add.fill("");
  console.log("✓ / in another field types a slash");

  // A card that arrives while a search is on shows up if it matches.
  await search.fill("cookie");
  await shows(["Fix Login bug"], "“cookie”");
  await write([["tk_search05", "Rotate keys", "Doing", [], "Rotate the cookie signing key."]]);
  await shows(["Fix Login bug", "Rotate keys"], "“cookie” after a matching card arrives");
  await search.fill("");
  console.log("✓ a card synced in during a search shows when it matches");

  // All view: the search covers every board's cards.
  await p.locator(".new-board").click();
  await p.locator(".new-board-dialog input[name=board-name]").fill("Gamma");
  await p.locator(".new-board-dialog button[type=submit]").click();
  await p.waitForURL(/[?&]b=gamma/, { timeout: 20000 });
  await p.waitForSelector(".add-card input", { timeout: 20000 });
  await write([["tk_gamma001", "Gamma card", "Todo", [], "Another login screen."]]);
  await shows(["Gamma card"], "Gamma board");
  await p.goto(base + "?view=all", { waitUntil: "load" });
  await p.locator(".card", { hasText: "Gamma card" }).waitFor({ timeout: 20000 });
  await p.locator(".board-search").fill("login");
  await shows(["Fix Login bug", "Release notes", "Gamma card"], "All view “login”");
  console.log("✓ All view: the search covers every board");

  console.log("\nPASS — board search works");
} finally {
  await browser.close();
}
