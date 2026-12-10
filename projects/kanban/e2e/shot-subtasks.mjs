// Screenshots for the subtasks + click-to-edit work: the board (tiles with subtask progress and
// staleness), the card view with ticked subtasks, and the editor a click in the text opens, at
// desktop and phone sizes in one light and one dark theme. Run against a `vite preview` of the
// built app:  PORT=8174 OUT=/tmp/riftpipe-ux/subtasks node shot-subtasks.mjs
import { mkdirSync } from "node:fs";
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8174";
const base = `http://127.0.0.1:${PORT}/`;
const OUT = process.env.OUT || "/tmp/riftpipe-ux/subtasks";
const TIMEOUT = 20000;
const DAY = 86_400_000;
mkdirSync(OUT, { recursive: true });

const THEMES = ["classic", "graphite-ice"];
const VIEWPORTS = [
  { name: "desktop", width: 1440, height: 900 },
  { name: "phone", width: 390, height: 844 },
];

const SHIP = "tk_shot0001";
const DESCRIPTION = [
  "Make long-running tickets show how far along they are.",
  "",
  "## Subtasks",
  "",
  "- [x] parse task items (`- [ ]` / `- [x]`)",
  "- [x] render them as checkboxes",
  "- [x] progress on the tile",
  "- [ ] progress by this heading",
  "- [ ] `riftboard subtask` add / done / undo",
  "- [ ] docs",
  "- [ ] screenshots",
  "",
  "## Notes",
  "",
  "See [the plan](https://example.invalid/plan) for the details.",
].join("\n");
// [id, title, column, days since the last change, description]
const CARDS = [
  [SHIP, "Subtasks with visible progress", "Doing", 9, DESCRIPTION],
  ["tk_shot0002", "Click the description to edit it", "Doing", 0.2, "## Subtasks\n\n- [x] click\n- [x] caret\n- [x] Enter\n- [x] placeholder"],
  ["tk_shot0003", "Groom the backlog", "Todo", 4, "- [ ] read\n- [ ] tag"],
  ["tk_shot0004", "Upgrade iroh", "Todo", 12, ""],
  ["tk_shot0005", "Fix the share dialog", "Todo", 0.5, ""],
  ["tk_shot0006", "Old release notes", "Done", 30, "- [x] write\n- [x] publish"],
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
      await p.evaluate(async ({ CARDS, DAY }) => {
        const device = "c0ffee00".repeat(8);
        const now = Date.now();
        const lines = [];
        let position = 1;
        for (const [id, title, column, days, description] of CARDS) {
          await window.riftpipe.writeFile(`tickets/${id}/row.toml`, `column = "${column}"\ndone = ${column === "Done"}\nposition = ${position++}\n`);
          await window.riftpipe.writeFile(`tickets/${id}/card.md`, `# ${title}\n${description ? `\n${description}\n` : ""}`);
          lines.push(JSON.stringify({ ts: new Date(now - days * DAY).toISOString(), device, kind: "card.create", id, column, title }));
        }
        await window.riftpipe.writeFile(`events/${device}.jsonl`, lines.join("\n") + "\n");
      }, { CARDS, DAY });
      await p.locator(".card .stale.very").first().waitFor({ timeout: TIMEOUT });
      await p.waitForTimeout(300);
      const tag = `${theme}-${vp.name}`;
      await p.screenshot({ path: `${OUT}/board-${tag}.png`, fullPage: vp.name === "phone" });

      await p.locator(".card .title-link", { hasText: "Subtasks with visible progress" }).click();
      await p.locator(".detail-description-view .md-subtasks-progress").waitFor({ timeout: TIMEOUT });
      await p.waitForTimeout(300);
      await p.screenshot({ path: `${OUT}/card-${tag}.png` });

      // Hover state of the clickable text, then a click in it: the editor, caret by the click.
      const para = p.locator(".detail-description-view p").first();
      await para.hover();
      await p.screenshot({ path: `${OUT}/card-hover-${tag}.png` });
      const box = await para.boundingBox();
      await p.mouse.click(box.x + Math.min(120, box.width / 2), box.y + 8);
      await p.waitForFunction(() => document.activeElement?.classList.contains("detail-description"), null, { timeout: TIMEOUT });
      await p.waitForTimeout(200);
      await p.screenshot({ path: `${OUT}/card-editing-${tag}.png` });
      await ctx.close();
      console.log(`shot ${tag}`);
    }
  }
  console.log(`OK shots in ${OUT}`);
} finally {
  await browser.close();
}
