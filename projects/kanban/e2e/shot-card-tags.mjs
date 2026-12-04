// Capture a card with a long title and several tags, in the project view and the All view, for
// visual evidence of the card layout (tag chips on their own row under the title).
// Run against a `vite preview` of the built app: PORT=8166 OUT=/tmp/riftboard-shots node shot-card-tags.mjs
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8166";
const base = `http://127.0.0.1:${PORT}/`;
const out = process.env.OUT || "/tmp";
const prefix = process.env.PREFIX || "card-tags";
const LONG = "Tag chips push the card title left; put them on their own row at the bottom";

const browser = await chromium.launch({ headless: true });
try {
  const p = await (await browser.newContext({ viewport: { width: 1100, height: 600 } })).newPage();
  await p.goto(base, { waitUntil: "load" });
  await openBoard(p);
  await p.evaluate(async (long) => {
    await window.riftpipe.writeFile("my-board/tickets/tk_shot0001/row.toml", 'column = "Todo"\ndone = false\nposition = 1\ntag-bug = true\ntag-ui = true\ntag-p1 = true\ntag-ungroomed = true\n');
    await window.riftpipe.writeFile("my-board/tickets/tk_shot0001/card.md", `# ${long}\n`);
    await window.riftpipe.writeFile("my-board/tickets/tk_shot0002/row.toml", 'column = "Todo"\ndone = false\nposition = 2\n');
    await window.riftpipe.writeFile("my-board/tickets/tk_shot0002/card.md", "# an untagged card\n");
  }, LONG);
  const card = p.locator(".card", { hasText: LONG });
  await card.waitFor({ timeout: 8000 });
  await p.waitForTimeout(300);
  const todo = p.locator(".column", { has: p.locator(".column-title", { hasText: "Todo" }) });
  await todo.screenshot({ path: `${out}/${prefix}-project.png` });

  await p.goto(base, { waitUntil: "load" }); // no ?p= → the All view
  await p.locator(".card", { hasText: LONG }).waitFor({ timeout: 8000 });
  await p.waitForTimeout(300);
  await todo.screenshot({ path: `${out}/${prefix}-all.png` });
  console.log(`wrote ${out}/${prefix}-project.png and ${out}/${prefix}-all.png`);
} finally {
  await browser.close();
}
