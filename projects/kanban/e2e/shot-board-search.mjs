// Screenshots for the board search: the board with its filter bar, a query narrowing the
// columns, the search together with the tag filter, and the no-match state, at desktop and phone
// sizes in one light and one dark theme. On a build without the search box it shoots only the
// board (the "before"). Run against a `vite preview` of the built app:
//   PORT=8183 OUT=/tmp/riftpipe-ux/board-search node shot-board-search.mjs
import { mkdirSync } from "node:fs";
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8183";
const base = `http://127.0.0.1:${PORT}/`;
const OUT = process.env.OUT || "/tmp/riftpipe-ux/board-search";
const TIMEOUT = 20000;
mkdirSync(OUT, { recursive: true });

const THEMES = ["classic", "graphite-ice"];
const VIEWPORTS = [
  { name: "desktop", width: 1440, height: 900 },
  { name: "phone", width: 390, height: 844 },
];

// [id, title, column, tags, description]
const CARDS = [
  ["tk_shot0001", "Search cards by text in the browser", "Doing", ["qol", "ui"], "A search box above the board narrows every column."],
  ["tk_shot0002", "Fix the share dialog", "Todo", ["bug", "ui"], "The copy button loses focus."],
  ["tk_shot0003", "Groom the backlog", "Todo", ["ungroomed"], "Read every card and tag it."],
  ["tk_shot0004", "Upgrade iroh", "Todo", [], "Pick up the relay fix; then search the logs for timeouts."],
  ["tk_shot0005", "Archive old cards", "Doing", ["qol"], ""],
  ["tk_shot0006", "Old release notes", "Done", [], "Write and publish."],
];

const browser = await chromium.launch({ headless: true });
try {
  for (const theme of THEMES) {
    for (const vp of VIEWPORTS) {
      const ctx = await browser.newContext({ viewport: { width: vp.width, height: vp.height }, colorScheme: theme === "classic" ? "light" : "dark" });
      await ctx.addInitScript((t) => localStorage.setItem("riftpipe-kanban-theme", t), theme);
      const p = await ctx.newPage();
      await p.goto(base, { waitUntil: "load" });
      await openBoard(p);
      await p.evaluate(async (CARDS) => {
        let position = 1;
        for (const [id, title, column, tags, description] of CARDS) {
          const tagLines = tags.map((t) => `tag-${t} = true\n`).join("");
          await window.riftpipe.writeFile(`tickets/${id}/row.toml`, `column = "${column}"\ndone = ${column === "Done"}\nposition = ${position++}\n${tagLines}`);
          await window.riftpipe.writeFile(`tickets/${id}/card.md`, `# ${title}\n${description ? `\n${description}\n` : ""}`);
        }
      }, CARDS);
      await p.locator(".card", { hasText: "Old release notes" }).waitFor({ timeout: TIMEOUT });
      await p.waitForTimeout(300);
      const tag = `${theme}-${vp.name}`;
      await p.screenshot({ path: `${OUT}/board-${tag}.png`, fullPage: vp.name === "phone" });

      if (await p.locator(".board-search").count()) {
        // `/` focuses the box (its focus ring shows); typing narrows every column.
        await p.evaluate(() => document.activeElement?.blur());
        await p.keyboard.press("/");
        await p.keyboard.type("search");
        await p.waitForTimeout(300);
        await p.screenshot({ path: `${OUT}/query-${tag}.png`, fullPage: vp.name === "phone" });

        await p.selectOption(".tag-filter", "ui");
        await p.locator(".board-search").focus();
        await p.waitForTimeout(300);
        await p.screenshot({ path: `${OUT}/query-and-tag-${tag}.png`, fullPage: vp.name === "phone" });

        await p.locator(".filter-chip").first().click();
        await p.locator(".board-search").fill("nothing like this");
        await p.waitForTimeout(300);
        await p.screenshot({ path: `${OUT}/nomatch-${tag}.png`, fullPage: vp.name === "phone" });
      }
      await ctx.close();
      console.log(`shot ${tag}`);
    }
  }
  console.log(`OK shots in ${OUT}`);
} finally {
  await browser.close();
}
