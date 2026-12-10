// Multi-board e2e on the board list: one tree per board. With no board the app asks to name the
// first one; New board keeps the first on the list; `?b=<slug>` and the `.board-select` switcher
// pick the live board (linkable, back/forward); the All view lists every board, the others
// read-only.
import { launchBrowser } from "./boards.mjs";
const PORT = process.env.PORT || "8164";
const base = `http://127.0.0.1:${PORT}/`;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const answers = []; // queued prompt() answers
const browser = await launchBrowser({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => d.type() === "prompt" ? d.accept(answers.shift() ?? "") : d.accept());
  const titles = () => p.$$eval(".card .title", (els) => els.map((e) => e.textContent?.trim()));
  const h1 = async () => (await p.locator("h1").textContent())?.trim();
  const column = (name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
  const hasTitle = (t) => p.waitForFunction((t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t), t, { timeout: 8000 });
  const onlyTitles = (want) => p.waitForFunction((want) => JSON.stringify([...document.querySelectorAll(".card .title")].map((e) => e.textContent?.trim()).sort()) === JSON.stringify(want), [...want].sort(), { timeout: 8000 })
    .catch(async () => fail(`expected cards ${JSON.stringify(want)}, got ${JSON.stringify(await titles())}`));
  const addIn = async (col, title) => { const i = column(col).locator(".add-card input"); await i.fill(title); await i.press("Enter"); await hasTitle(title); };
  const fsList = (path) => p.evaluate((path) => window.riftpipe.listDir(path), path);
  const fsRead = (path) => p.evaluate((path) => window.riftpipe.readFile(path), path);
  const switcher = () => p.$$eval(".board-select option", (els) => els.map((e) => e.textContent?.trim()));

  await p.goto(base, { waitUntil: "load" });
  await p.waitForSelector(".first-board", { timeout: 20000 });
  if (await p.locator(".add-card input").count()) fail("a browser with no board must show no columns");
  await p.locator(".first-board input[name=board-name]").fill("Alpha");
  await p.locator(".first-board button[type=submit]").click();
  await p.waitForURL(/[?&]b=alpha/, { timeout: 20000 });
  await p.waitForSelector(".add-card input", { timeout: 8000 });
  if ((await h1()) !== "Alpha") fail(`h1 = ${await h1()}`);
  await addIn("Todo", "alpha card");
  if ((await fsList("tickets")).length !== 1) fail("alpha card should be under the tree's tickets/");
  if (!(await fsRead("board.md"))?.startsWith("# Alpha\n")) fail("board.md not written at the tree root");
  if (!/name = "Alpha"/.test((await fsRead("riftpipe-board.toml")) ?? "")) fail("riftpipe-board.toml should name the board");
  console.log("✓ first-board form → board.md at the tree root, ?b=alpha, its own cards");

  await p.locator(".new-board").click();
  await p.locator(".new-board-dialog input[name=board-name]").fill("Beta");
  await p.locator(".new-board-dialog button[type=submit]").click();
  await p.waitForURL(/[?&]b=beta/, { timeout: 20000 });
  await p.waitForSelector(".new-board-dialog", { state: "detached", timeout: 8000 });
  await addIn("Doing", "beta card");
  await onlyTitles(["beta card"]);
  if (!(await fsRead("board.md"))?.startsWith("# Beta\n")) fail("Beta's tree should hold its own board.md");
  if (JSON.stringify(await switcher()) !== '["Alpha","Beta","All boards"]') fail(`switcher = ${JSON.stringify(await switcher())}`);
  console.log("✓ New board → a separate board; the first board stays on the list");

  await p.selectOption(".board-select", "b:alpha");
  await p.waitForURL(/[?&]b=alpha/, { timeout: 20000 });
  await onlyTitles(["alpha card"]);
  await p.goBack();
  await p.waitForURL(/[?&]b=beta/, { timeout: 8000 });
  await onlyTitles(["beta card"]);
  console.log("✓ switcher shows only the chosen board's cards; back/forward (popstate)");

  await p.goto(base + "?b=alpha", { waitUntil: "load" });
  await onlyTitles(["alpha card"]);
  answers.push("Alpha Renamed");
  await p.locator(".rename-board").click();
  await p.waitForFunction(() => document.querySelector("h1")?.textContent?.trim() === "Alpha Renamed", null, { timeout: 8000 });
  const bmd = await fsRead("board.md");
  if (!bmd?.startsWith("# Alpha Renamed\n") || !bmd.includes("- Todo")) fail(`rename wrote ${JSON.stringify(bmd)}`);
  if (!/[?&]b=alpha/.test(p.url())) fail("rename must keep the slug");
  await p.waitForFunction(() => [...document.querySelectorAll(".board-select option")].some((o) => o.textContent?.trim() === "Alpha Renamed"), null, { timeout: 8000 });
  console.log("✓ deep link ?b=alpha + rename keeps the slug, the switcher shows the new name");

  await p.goto(base + "?b=nope", { waitUntil: "load" });
  await p.waitForURL(/[?&]b=alpha/, { timeout: 20000 });
  await onlyTitles(["alpha card"]);
  console.log("✓ a slug not on the list → the last board");

  await p.selectOption(".board-select", "all");
  await p.waitForURL(/[?&]view=all/, { timeout: 8000 });
  await hasTitle("beta card");
  if ((await h1()) !== "All boards") fail(`All h1 = ${await h1()}`);
  for (const t of ["alpha card", "beta card"]) if (!(await titles()).includes(t)) fail(`All view misses ${t}`);
  const betaCard = p.locator(".card", { hasText: "beta card" });
  if (!(await betaCard.getAttribute("class"))?.includes("readonly")) fail("another board's card should be read-only in the All view");
  if (await betaCard.locator('input[type="checkbox"]').count()) fail("a read-only card has no done checkbox");
  if ((await p.locator(".card", { hasText: "alpha card" }).getAttribute("class"))?.includes("readonly")) fail("the live board's card must stay editable");
  console.log("✓ All view: every board's cards, the other board's read-only");

  const [aid] = await fsList("tickets");
  await p.locator(".card", { hasText: "alpha card" }).dragTo(column("Doing"));
  await p.waitForFunction(async (aid) => (await window.riftpipe.readFile(`tickets/${aid}/row.toml`))?.includes('column = "Doing"'), aid, { timeout: 8000 });
  await addIn("Todo", "alpha from all");
  if ((await fsList("tickets")).length !== 2) fail("All-view add should land on the live board");
  console.log("✓ drag and add in the All view write the live board");

  const tag = (await p.locator(".card", { hasText: "alpha card" }).locator(".project-tag").textContent())?.trim();
  if (tag !== "Alpha Renamed") fail(`alpha card's board chip = ${tag}`);
  await p.locator(".project-filter-item", { hasText: "Beta" }).locator("input").uncheck();
  if (!new URL(p.url()).searchParams.getAll("hideboard").includes("beta")) fail(`hiding Beta should put hideboard=beta in the URL: ${p.url()}`);
  await p.waitForFunction(() => ![...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === "beta card"), null, { timeout: 8000 })
    .catch(() => fail("unchecking Beta should hide its cards"));
  await p.locator(".project-filter-item", { hasText: "Beta" }).locator("input").check();
  if (new URL(p.url()).searchParams.has("hideboard")) fail(`showing Beta again should drop hideboard from the URL: ${p.url()}`);
  await hasTitle("beta card");
  console.log("✓ board chips + filter");

  await betaCard.click();
  await p.waitForURL(/[?&]b=beta/, { timeout: 20000 });
  await p.waitForSelector(".drawer .detail-title", { timeout: 8000 });
  if ((await p.locator(".drawer .detail-title").inputValue()) !== "beta card") fail("the drawer opened the wrong card");
  await p.locator(".drawer-close").click();
  await onlyTitles(["beta card"]);
  console.log("✓ a read-only card opens its board, then the card");

  await p.locator(".activity-toggle").click();
  await p.waitForSelector(".activity .event-row", { timeout: 8000 });
  await p.waitForFunction(() => [...document.querySelectorAll(".activity .event-what")].some((e) => e.textContent?.includes("beta card")), null, { timeout: 8000 })
    .catch(() => fail("beta activity misses its own card"));
  const lines = await p.$$eval(".activity .event-what", (els) => els.map((e) => e.textContent ?? ""));
  if (lines.some((l) => l.includes("alpha card"))) fail(`beta activity leaks: ${JSON.stringify(lines)}`);
  console.log("✓ activity is the live board's own log");

  console.log("\nPASS — multi-board works");
} finally {
  await browser.close();
}
