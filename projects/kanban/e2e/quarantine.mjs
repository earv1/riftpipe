// ".legacy-root/" quarantine e2e: files a pre-board-scoping version left behind
// are listed in a "Recovered files" panel and restored into the current board (never over
// a file it already has).
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8160";
const base = `http://127.0.0.1:${PORT}/`;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };

const browser = await chromium.launch({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => d.accept());

  await p.goto(base, { waitUntil: "load" });
  await openBoard(p, { timeout: 20000 });

  // Seed a quarantine as a pre-scoping version would have left it: files at
  // the OPFS root, under .legacy-root/ (this app never writes there itself).
  await p.evaluate(async (files) => {
    async function put(path, text) {
      const root = await navigator.storage.getDirectory();
      const legacy = await root.getDirectoryHandle(".legacy-root", { create: true });
      const parts = path.split("/");
      const file = parts.pop();
      let dir = legacy;
      for (const d of parts) dir = await dir.getDirectoryHandle(d, { create: true });
      const handle = await dir.getFileHandle(file, { create: true });
      const w = await handle.createWritable();
      await w.write(text);
      await w.close();
    }
    for (const [path, text] of files) await put(path, text);
  }, [
    ["tickets/tk_quar0001/card.md", "# Quarantined card\n"],
    ["tickets/tk_quar0001/meta.toml", 'column = "Todo"\nposition = 1\ndone = false\n'],
    ["board.md", "# Old board\n\n## Todo\n"],
  ]);
  console.log("✓ seeded a pre-scoping tree under .legacy-root/");

  // Toggle appears, with the count.
  await p.reload({ waitUntil: "load" });
  await p.waitForSelector(".quarantine-toggle", { timeout: 20000 });
  const toggleText = await p.locator(".quarantine-toggle").textContent();
  if (!toggleText?.includes("(3)")) fail(`toggle should show (3), got ${toggleText}`);
  await p.locator(".quarantine-toggle").click();
  const items = await p.$$eval(".quarantine-item code", (els) => els.map((e) => e.textContent?.trim()));
  for (const path of ["tickets/tk_quar0001/card.md", "tickets/tk_quar0001/meta.toml", "board.md"]) {
    if (!items.includes(path)) fail(`quarantine list missing ${path}, got ${JSON.stringify(items)}`);
  }
  console.log("✓ Recovered files panel lists all three quarantined paths:", JSON.stringify(items));

  // Restore all: the files go back to the tree root, which is this board. Its own board.md is
  // never overwritten, so the old board.md stays quarantined; the old card joins this board.
  await p.locator(".quarantine-restore-all").click();
  await p.waitForSelector(".quarantine-msg", { timeout: 8000 });
  const msg = await p.locator(".quarantine-msg").textContent();
  if (!msg?.includes("Restored 2 files") || !msg.includes("this board already has a file there): board.md")) {
    fail(`restore message should say 2 files restored and board.md kept, got ${msg}`);
  }
  const restored = () => p.evaluate(() => riftpipe.readFile("tickets/tk_quar0001/card.md"));
  if ((await restored()) !== "# Quarantined card\n") fail(`the card was not restored into this board, got ${JSON.stringify(await restored())}`);
  await p.waitForSelector(".card .title:text-is('Quarantined card')", { timeout: 8000 });
  const mine = await p.evaluate(() => riftpipe.readFile("board.md"));
  if (!mine?.startsWith("# My Board\n")) fail(`this board's board.md must be untouched, got ${JSON.stringify(mine)}`);
  if (JSON.stringify(await p.evaluate(() => riftpipe.listQuarantine())) !== '["board.md"]') {
    fail(`only the old board.md should stay quarantined, got ${JSON.stringify(await p.evaluate(() => riftpipe.listQuarantine()))}`);
  }
  const left = await p.locator(".quarantine-toggle").textContent();
  if (!left?.includes("(1)")) fail(`the toggle should show (1) left, got ${left}`);
  console.log("✓ Restore all → the old card is on this board; its board.md untouched, the old board.md still quarantined");

  // Reload: the restored card persisted, the old board.md is still the only quarantined file.
  await p.reload({ waitUntil: "load" });
  await openBoard(p, { timeout: 20000 });
  await p.waitForSelector(".card .title:text-is('Quarantined card')", { timeout: 20000 });
  if (JSON.stringify(await p.evaluate(() => riftpipe.listQuarantine())) !== '["board.md"]') fail("listQuarantine should hold only board.md after reload");
  console.log("✓ the restored card and the remaining quarantine persist across reload");

  console.log("\nPASS — quarantine list and restore work end to end");
} finally {
  await browser.close();
}
