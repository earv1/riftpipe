// Screenshots for shareable card links and artifact links: the card pop-up with its Copy link
// button (and the Copied confirmation) and linked card ids / PR / commits, the clean address bar,
// and the message a card link shows on a device without the board — at desktop and phone sizes in
// one light and one dark theme. Run against a `vite preview` of the built app:
//   PORT=8177 OUT=/tmp/riftpipe-ux/card-links node shot-card-links.mjs
import { mkdirSync } from "node:fs";
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8177";
const base = `http://127.0.0.1:${PORT}/`;
const OUT = process.env.OUT || "/tmp/riftpipe-ux/card-links";
const TIMEOUT = 20000;
mkdirSync(OUT, { recursive: true });

const THEMES = ["classic", "graphite-ice"];
const VIEWPORTS = [
  { name: "desktop", width: 1440, height: 900 },
  { name: "phone", width: 390, height: 844 },
];

const LINKS = "tk_91ba9229";
const DESCRIPTION = [
  "Share a link that opens this card on any device that has the board.",
  "",
  "Builds on tk_e4fb8fce; the id format is kept (`tk_` + 8 hex).",
  "",
  "## Artifacts",
  "",
  "- Code: 2b83f78, 99ebf5c, f09a84e",
  "- PR #42",
].join("\n");
// [id, title, column, description]
const CARDS = [
  [LINKS, "Shareable card links", "Doing", DESCRIPTION],
  ["tk_e4fb8fce", "Artifacts with links", "Doing", ""],
  ["tk_0a1b2c3d", "Groom the backlog", "Todo", ""],
];

const browser = await chromium.launch({ headless: true });
try {
  for (const theme of THEMES) {
    for (const vp of VIEWPORTS) {
      const tag = `${theme}-${vp.name}`;
      const opts = { viewport: { width: vp.width, height: vp.height }, colorScheme: theme === "classic" ? "light" : "dark" };
      const ctx = await browser.newContext({ ...opts, permissions: ["clipboard-read", "clipboard-write"] });
      await ctx.addInitScript((t) => localStorage.setItem("riftpipe-kanban-theme", t), theme);
      const p = await ctx.newPage();
      await p.goto(base, { waitUntil: "load" });
      await openBoard(p);
      await p.evaluate(async (CARDS) => {
        const r = window.riftpipe;
        const md = await r.readFile("board.md");
        await r.writeFile("board.md", md.replace(/^(# .*\n)/, "$1\nrepo: earv1/riftpipe\n"));
        let position = 1;
        for (const [id, title, column, description] of CARDS) {
          await r.writeFile(`tickets/${id}/row.toml`, `column = "${column}"\ndone = false\nposition = ${position++}\n`);
          await r.writeFile(`tickets/${id}/card.md`, `# ${title}\n${description ? `\n${description}\n` : ""}`);
        }
        await r.writeFile(`tickets/${CARDS[0][0]}/comments/2026-01-01T12-00-00.000Z__worker.md`, "done: 2b83f78 — see tk_e4fb8fce for the links\n");
      }, CARDS);
      await p.reload({ waitUntil: "load" });
      await p.locator(".card .title-link", { hasText: "Shareable card links" }).click();
      await p.locator(".detail-description-view a.md-card-link").first().waitFor({ timeout: TIMEOUT });
      await p.locator(".comment-text a.md-card-link").first().waitFor({ timeout: TIMEOUT });
      await p.waitForTimeout(300);
      await p.screenshot({ path: `${OUT}/card-${tag}.png` });
      await p.locator(".copy-card-link").click();
      await p.waitForFunction(() => document.querySelector(".copy-card-link")?.textContent?.includes("Copied"), null, { timeout: TIMEOUT });
      await p.screenshot({ path: `${OUT}/card-copied-${tag}.png` });
      console.log(`${tag}: URL ${p.url()} · copied ${await p.evaluate(() => navigator.clipboard.readText())}`);
      await ctx.close();

      // A device without the board opens the link.
      const fresh = await browser.newContext(opts);
      await fresh.addInitScript((t) => localStorage.setItem("riftpipe-kanban-theme", t), theme);
      const q = await fresh.newPage();
      await q.goto(`${base}?b=riftpipe&card=${LINKS}`, { waitUntil: "load" });
      await q.locator(".missing-board").waitFor({ timeout: TIMEOUT });
      await q.waitForTimeout(300);
      await q.screenshot({ path: `${OUT}/missing-board-${tag}.png` });
      await fresh.close();
      console.log(`shot ${tag}`);
    }
  }
  console.log(`OK shots in ${OUT}`);
} finally {
  await browser.close();
}
