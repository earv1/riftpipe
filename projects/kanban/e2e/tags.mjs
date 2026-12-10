// Tags e2e: chips on cards, drawer add/remove + Mark groomed, tag filter in both the board
// view and the All view.
import { launchBrowser, openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8178";
const base = `http://127.0.0.1:${PORT}/`;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const browser = await launchBrowser({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => d.accept());
  const titles = () => p.$$eval(".card .title", (els) => els.map((e) => e.textContent?.trim()));
  const column = (name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
  const hasTitle = (t) => p.waitForFunction((t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t), t, { timeout: 8000 });
  const addIn = async (col, title) => { const i = column(col).locator(".add-card input"); await i.fill(title); await i.press("Enter"); await hasTitle(title); };
  const fsList = (path) => p.evaluate((path) => window.riftpipe.listDir(path), path);
  const fsRead = (path) => p.evaluate((path) => window.riftpipe.readFile(path), path);
  const LONG = "a long card title that would be squeezed to a narrow column by inline tag chips";
  /** The LONG card's chips are one `.card-tags` row below its title (and its project chip, in
   *  the All view, a row above), and the title spans most of the card's width. */
  const checkLayout = async (where) => {
    const box = async (sel) => (await p.locator(".card", { hasText: LONG }).locator(sel).first().boundingBox()) ?? fail(`${where}: no ${sel} on the long card`);
    const [card, title, tags] = [await box(":scope"), await box(".title"), await box(".card-tags")];
    const chips = await p.locator(".card", { hasText: LONG }).locator(".card-tags .tag-chip").count();
    if (chips !== 4) fail(`${where}: expected 4 chips in .card-tags, got ${chips}`);
    if (tags.y < title.y + title.height - 1) fail(`${where}: chips row (y=${tags.y}) overlaps the title (bottom ${title.y + title.height})`);
    if (title.width < card.width * 0.6) fail(`${where}: title is ${title.width}px of a ${card.width}px card`);
    if (where === "All view") {
      const proj = await box(".project-tag");
      if (proj.y + proj.height > title.y + 1) fail(`${where}: the project chip should sit above the title`);
    }
    console.log(`✓ ${where}: tag chips on their own row under a full-width title`);
  };

  await p.goto(base, { waitUntil: "load" });
  await openBoard(p);
  await addIn("Todo", "tag me");
  await p.locator(".card .title-link", { hasText: "tag me" }).click();
  await p.waitForSelector(".drawer .detail-title", { timeout: 8000 });

  await p.locator(".drawer .tag-input").fill("Bug");
  await p.locator(".drawer .tag-input").press("Enter");
  await p.waitForFunction(() => [...document.querySelectorAll(".drawer .tag-chip")].some((e) => e.textContent?.includes("#bug")), null, { timeout: 8000 });
  console.log("✓ tag-input adds a tag chip");

  const tickets = await fsList("tickets");
  let id = null;
  for (const t of tickets) if ((await fsRead(`tickets/${t}/card.md`))?.startsWith("# tag me")) id = t;
  if (!id) fail(`couldn't find “tag me”'s ticket dir among ${JSON.stringify(tickets)}`);
  if (!(await fsRead(`tickets/${id}/row.toml`))?.includes("tag-bug = true")) fail("row.toml should carry tag-bug = true");
  console.log("✓ tag persisted as tag-bug = true in row.toml");

  await p.locator(".drawer .tag-chip .tag-remove").click();
  await p.waitForFunction(
    async (id) => !((await window.riftpipe.readFile(`tickets/${id}/row.toml`)) ?? "").includes("tag-bug"),
    id,
    { timeout: 8000 },
  );
  console.log("✓ tag-remove clears tag-bug");
  await p.locator(".drawer .tag-input").fill("bug");
  await p.locator(".drawer .tag-input").press("Enter");
  await p.waitForFunction(() => [...document.querySelectorAll(".drawer .tag-chip")].some((e) => e.textContent?.includes("#bug")), null, { timeout: 8000 });
  await p.locator(".drawer-close").click();
  await p.waitForSelector(".drawer", { state: "detached", timeout: 8000 });

  // An agent's card, written directly (no app round-trip): tagged #ungroomed on arrival.
  await p.evaluate(async () => {
    await window.riftpipe.writeFile("tickets/tk_agent001/row.toml", 'column = "Todo"\ndone = false\nposition = 9\ntag-ungroomed = true\n');
    await window.riftpipe.writeFile("tickets/tk_agent001/card.md", "# agent card\n");
  });
  await hasTitle("agent card");
  if (!(await p.locator(".card", { hasText: "agent card" }).locator(".tag-chip.ungroomed").count())) {
    fail("agent card should show a .tag-chip.ungroomed");
  }
  console.log("✓ an agent-written card shows the #ungroomed chip");

  // Layout: a card's chips sit on their own row under the title, which keeps the card's width.
  await p.evaluate(async (long) => {
    await window.riftpipe.writeFile("tickets/tk_layout01/row.toml", 'column = "Todo"\ndone = false\nposition = 10\ntag-ui = true\ntag-p1 = true\ntag-needs-design = true\ntag-ungroomed = true\n');
    await window.riftpipe.writeFile("tickets/tk_layout01/card.md", `# ${long}\n`);
  }, LONG);
  await hasTitle(LONG);
  await checkLayout("project view");

  await p.selectOption(".tag-filter", "bug");
  if (JSON.stringify(await titles()) !== JSON.stringify(["tag me"])) fail(`#bug filter = ${JSON.stringify(await titles())}`);
  await p.locator('.filter-chip[data-filter="tag:bug"]').click();
  await p.selectOption(".tag-filter", "!ungroomed");
  { const ts = await titles(); if (!ts.includes("tag me") || ts.includes("agent card")) fail(`groomed-only filter = ${JSON.stringify(ts)}`); }
  await p.locator('.filter-chip[data-filter="notag:ungroomed"]').click();
  { const ts = await titles(); if (!ts.includes("tag me") || !ts.includes("agent card")) fail(`cleared filter = ${JSON.stringify(ts)}`); }
  console.log("✓ tag filter: #bug, groomed-only, and cleared");

  await p.locator(".card .title-link", { hasText: "agent card" }).click();
  await p.waitForSelector(".drawer .detail-title", { timeout: 8000 });
  await p.locator(".drawer .groom-btn").click();
  await p.waitForFunction(
    async () => !((await window.riftpipe.readFile("tickets/tk_agent001/row.toml")) ?? "").includes("tag-ungroomed"),
    null,
    { timeout: 8000 },
  );
  if (!(await fsRead("tickets/tk_agent001/row.toml"))?.includes('column = "Todo"')) fail("grooming must not move the card");
  await p.locator(".drawer-close").click();
  await p.waitForSelector(".drawer", { state: "detached", timeout: 8000 });
  console.log("✓ Mark groomed clears #ungroomed without moving the card");

  // All view: a tag filter matches across every board on the list.
  await p.locator(".new-board").click();
  await p.locator(".new-board-dialog input[name=board-name]").fill("Gamma");
  await p.locator(".new-board-dialog button[type=submit]").click();
  await p.waitForURL(/[?&]b=gamma/, { timeout: 20000 });
  await addIn("Todo", "gamma card");
  await p.locator(".card .title-link", { hasText: "gamma card" }).click();
  await p.waitForSelector(".drawer .detail-title", { timeout: 8000 });
  await p.locator(".drawer .tag-input").fill("bug");
  await p.locator(".drawer .tag-input").press("Enter");
  await p.waitForFunction(() => [...document.querySelectorAll(".drawer .tag-chip")].some((e) => e.textContent?.includes("#bug")), null, { timeout: 8000 });
  await p.locator(".drawer-close").click();
  await p.waitForSelector(".drawer", { state: "detached", timeout: 8000 });

  await p.goto(base + "?view=all", { waitUntil: "load" });
  await hasTitle("gamma card");
  await checkLayout("All view");
  await p.selectOption(".tag-filter", "bug");
  await p.waitForFunction(
    (want) => JSON.stringify([...document.querySelectorAll(".card .title")].map((e) => e.textContent?.trim()).sort()) === want,
    JSON.stringify(["gamma card", "tag me"]),
    { timeout: 8000 },
  ).catch(async () => fail(`All-view #bug filter = ${JSON.stringify(await titles())}`));
  console.log("✓ All view: tag filter matches across every board");

  console.log("\nPASS — tags work");
} finally {
  await browser.close();
}
