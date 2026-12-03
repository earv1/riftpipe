// Multi-board e2e: every board is a project in a <slug>/ dir of one tree; with no project the
// app offers to create one; ?p=<slug> picks a board, no param is the All view (linkable,
// back/forward); an old root board is moved into a project.
import { chromium } from "playwright";
const PORT = process.env.PORT || "8164";
const base = `http://127.0.0.1:${PORT}/`;
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const answers = []; // queued prompt() answers
let lastDialog = "";
const browser = await chromium.launch({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => { lastDialog = d.message(); return d.type() === "prompt" ? d.accept(answers.shift() ?? "") : d.accept(); });
  const titles = () => p.$$eval(".card .title", (els) => els.map((e) => e.textContent?.trim()));
  const h1 = async () => (await p.locator("h1").textContent())?.trim();
  const column = (name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
  const hasTitle = (t) => p.waitForFunction((t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t), t, { timeout: 8000 });
  const addIn = async (col, title) => { const i = column(col).locator(".add-card input"); await i.fill(title); await i.press("Enter"); await hasTitle(title); };
  const fsList = (path) => p.evaluate((path) => window.riftpipe.listDir(path), path);
  const fsRead = (path) => p.evaluate((path) => window.riftpipe.readFile(path), path);

  await p.goto(base, { waitUntil: "load" });
  await p.waitForSelector(".first-project", { timeout: 20000 });
  if (await p.locator(".add-card input").count()) fail("an empty tree must show no columns");
  if ((await fsList("")).some((n) => n === "board.md" || n === "tickets")) fail("nothing may be written at the root");
  await p.locator(".first-project input").fill("Alpha");
  await p.locator(".first-project button[type=submit]").click();
  await p.waitForURL(/[?&]p=alpha/, { timeout: 8000 });
  await p.waitForSelector(".add-card input", { timeout: 8000 });
  if ((await h1()) !== "Alpha") fail(`h1 = ${await h1()}`);
  await addIn("Todo", "alpha card");
  if ((await fsList("alpha/tickets")).length !== 1) fail("alpha card should be under alpha/tickets/");
  if (!(await fsRead("alpha/board.md"))?.startsWith("# Alpha\n")) fail("alpha/board.md not written");
  if ((await fsRead("board.md")) !== null) fail("no root board.md");
  console.log("✓ first-project form → alpha/board.md, ?p=alpha, its own cards");

  answers.push("Beta");
  await p.locator(".new-project").click();
  await p.waitForURL(/[?&]p=beta/, { timeout: 8000 });
  await addIn("Doing", "beta card");
  if (JSON.stringify(await titles()) !== '["beta card"]') fail(`beta shows ${JSON.stringify(await titles())}`);
  console.log("✓ New project → a separate board");

  answers.push("alpha");
  await p.locator(".new-project").click();
  await wait(500);
  if (!lastDialog.includes("already exists")) fail(`duplicate project should alert, got ${lastDialog}`);
  if (!/[?&]p=beta/.test(p.url())) fail("a failed create must not navigate");
  answers.push("Events");
  await p.locator(".new-project").click();
  await wait(500);
  if (!lastDialog.includes("can't name a project")) fail(`reserved name should alert, got ${lastDialog}`);
  console.log("✓ duplicate and reserved names refused");

  await p.selectOption(".project-select", "p:alpha");
  await p.waitForURL(/[?&]p=alpha/, { timeout: 8000 });
  await hasTitle("alpha card");
  await p.goBack();
  await p.waitForURL(/[?&]p=beta/, { timeout: 8000 });
  await hasTitle("beta card");
  console.log("✓ switcher + back/forward (popstate)");

  await p.goto(base + "?p=alpha", { waitUntil: "load" });
  await hasTitle("alpha card");
  answers.push("Alpha Renamed");
  await p.locator(".rename-project").click();
  await p.waitForFunction(() => document.querySelector("h1")?.textContent?.trim() === "Alpha Renamed", null, { timeout: 8000 });
  const bmd = await fsRead("alpha/board.md");
  if (!bmd?.startsWith("# Alpha Renamed\n") || !bmd.includes("- Todo")) fail(`rename wrote ${JSON.stringify(bmd)}`);
  if (!/[?&]p=alpha/.test(p.url())) fail("rename must keep the slug");
  console.log("✓ deep link ?p=alpha + rename keeps the folder");

  await p.goto(base + "?p=nope", { waitUntil: "load" });
  await p.waitForSelector(".project-missing", { timeout: 20000 });
  if (await p.locator(".add-card input").count()) fail("a missing project shows no columns");
  if ((await fsList("")).includes("nope")) fail("opening ?p=nope must not create it");
  console.log("✓ unknown project → notice, nothing created");

  await p.goto(base, { waitUntil: "load" });
  await hasTitle("beta card");
  if ((await h1()) !== "All projects") fail(`All h1 = ${await h1()}`);
  for (const t of ["alpha card", "beta card"]) if (!(await titles()).includes(t)) fail(`All view misses ${t}`);
  console.log("✓ no param = All view: every board's cards");

  const [aid] = await fsList("alpha/tickets");
  await p.locator(".card", { hasText: "alpha card" }).dragTo(column("Doing"));
  await p.waitForFunction(async (aid) => (await window.riftpipe.readFile(`alpha/tickets/${aid}/row.toml`))?.includes('column = "Doing"'), aid, { timeout: 8000 });
  console.log("✓ drag in All view writes the card's own board");

  const todo = column("Todo");
  await todo.locator(".add-card-project").selectOption("p:beta");
  await todo.locator(".add-card input").fill("beta from all");
  await todo.locator(".add-card input").press("Enter");
  await hasTitle("beta from all");
  if ((await fsList("beta/tickets")).length !== 2) fail("All-view add should land in beta/tickets/");
  console.log("✓ All-view add asks which project");

  // An old single board at the root (as an old-version peer would write it) moves into a project.
  await p.evaluate(async () => {
    await window.riftpipe.writeFile("tickets/tk_old00001/row.toml", 'column = "Todo"\ndone = false\nposition = 0\n');
    await window.riftpipe.writeFile("tickets/tk_old00001/card.md", "# old card\n");
    await window.riftpipe.writeFile("board.md", "# Legacy Board\n\n- Todo\n- Done\n");
  });
  await p.waitForSelector(".root-board-banner .migrate-root", { timeout: 15000 });
  if ((await fsRead("board.md")) === null) fail("the root board must not move before the user asks");
  await p.locator(".root-board-banner .migrate-root").click();
  await p.waitForFunction(() => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === "old card"), null, { timeout: 15000 });
  if ((await fsRead("legacy-board/tickets/tk_old00001/card.md")) !== "# old card\n") fail("old card not moved to legacy-board/");
  if ((await fsRead("board.md")) !== null || (await fsList("tickets")).length) fail("root board left behind");
  if ((await fsRead("legacy-board/board.md")) !== "# Legacy Board\n\n- Todo\n- Done\n") fail("legacy board.md not kept verbatim");
  console.log("✓ an old root board written at the root moves into its own project on request");

  const tag = (await p.locator(".card", { hasText: "alpha card" }).locator(".project-tag").textContent())?.trim();
  if (tag !== "Alpha Renamed") fail(`alpha card's project chip = ${tag}`);
  await p.locator(".project-filter-item", { hasText: "Beta" }).locator("input").uncheck();
  await wait(300);
  if ((await titles()).includes("beta card")) fail("unchecking Beta should hide its cards");
  await p.locator(".project-filter-item", { hasText: "Beta" }).locator("input").check();
  await hasTitle("beta card");
  console.log("✓ project chips + filter");

  await p.locator(".card .title-link", { hasText: "beta card" }).click();
  await p.waitForSelector(".drawer .detail-title", { timeout: 8000 });
  if ((await p.locator(".drawer .detail-title").inputValue()) !== "beta card") fail("drawer opened the wrong card");
  await p.locator(".drawer .add-comment textarea").fill("from all");
  await p.locator(".drawer .add-comment button").click();
  await p.waitForSelector(".drawer .comment-text", { timeout: 8000 });
  await p.locator(".drawer-close").click();
  console.log("✓ card drawer works on a project card from All view");
  const activity = async () => {
    await p.locator(".activity-toggle").click();
    await p.waitForSelector(".activity .event-row", { timeout: 8000 });
    await wait(500);
    return p.$$eval(".activity .event-what", (els) => els.map((e) => e.textContent ?? ""));
  };
  if (!(await fsList("alpha/events")).length) fail("alpha's events should be in alpha/events/");
  let lines = await activity();
  if (!lines.some((l) => l.includes("alpha card")) || !lines.some((l) => l.includes("beta card"))) fail(`All activity misses a project: ${JSON.stringify(lines)}`);
  if (!(await p.locator(".activity .event-project").count())) fail("All activity shows no project labels");
  await p.locator('.activity .event-row[data-kind="card.create"] .event-open', { hasText: "beta card" }).first().click();
  await p.waitForSelector(".drawer .detail-title", { timeout: 8000 });
  if ((await p.locator(".drawer .detail-title").inputValue()) !== "beta card") fail("activity row opened the wrong card");
  const hist = await p.$$eval(".drawer .card-history .event-what", (els) => els.map((e) => e.textContent ?? ""));
  if (!hist.some((l) => l.includes("created"))) fail(`beta card history empty: ${JSON.stringify(hist)}`);
  console.log("✓ All activity merges every board's log; rows open the right card");

  await p.goto(base + "?p=beta", { waitUntil: "load" });
  await hasTitle("beta card");
  lines = await activity();
  if (!lines.some((l) => l.includes("beta card"))) fail("beta activity misses its own card");
  if (lines.some((l) => l.includes("alpha card") || l.includes("old card"))) fail(`beta activity leaks: ${JSON.stringify(lines)}`);
  console.log("✓ project activity is scoped to its own log");

  console.log("\nPASS — multi-board works");
} finally {
  await browser.close();
}
