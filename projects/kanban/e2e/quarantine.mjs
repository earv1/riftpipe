// ".legacy-root/" quarantine e2e: files a pre-board-scoping version left behind
// are listed in a "Recovered files" panel and restored into the current board.
import { chromium } from "playwright";
const PORT = process.env.PORT || "8160";
const base = `http://127.0.0.1:${PORT}/`;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };

const browser = await chromium.launch({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => d.accept());

  await p.goto(base, { waitUntil: "load" });
  await p.waitForSelector(".add-card input", { timeout: 20000 });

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

  // Restore all: the card.md/meta.toml pair becomes a card; board.md is
  // skipped because this board already has its own board.md.
  await p.locator(".quarantine-restore-all").click();
  await p.waitForFunction(
    () => Array.from(document.querySelectorAll(".card .title")).some((e) => e.textContent?.trim() === "Quarantined card"),
    null,
    { timeout: 8000 },
  );
  await p.waitForSelector(".quarantine-msg", { timeout: 8000 });
  const msg = await p.locator(".quarantine-msg").textContent();
  if (!msg?.includes("board.md")) fail(`restore message should mention board.md, got ${msg}`);
  const toggleAfter = await p.locator(".quarantine-toggle").textContent();
  if (!toggleAfter?.includes("(1)")) fail(`toggle should show (1) after restoring, got ${toggleAfter}`);
  const h1 = await p.locator("h1").textContent();
  if (h1?.trim() !== "My Board") fail(`board.md should not be overwritten, h1=${h1}`);
  console.log("✓ Restore all moved the card into this board, skipped board.md (already present)");

  // Reload: the restored card persisted, and board.md is still quarantined.
  await p.reload({ waitUntil: "load" });
  await p.waitForSelector(".card .title", { timeout: 20000 });
  const titles = await p.$$eval(".card .title", (els) => els.map((e) => e.textContent?.trim()));
  if (!titles.includes("Quarantined card")) fail(`restored card lost after reload, got ${JSON.stringify(titles)}`);
  const toggleReloaded = await p.locator(".quarantine-toggle").textContent();
  if (!toggleReloaded?.includes("(1)")) fail(`toggle should still show (1) after reload, got ${toggleReloaded}`);
  const remaining = await p.evaluate(() => riftpipe.listQuarantine());
  if (JSON.stringify(remaining) !== JSON.stringify(["board.md"])) {
    fail(`listQuarantine should be ["board.md"], got ${JSON.stringify(remaining)}`);
  }
  console.log("✓ restored card and remaining quarantine (board.md) both persist across reload");

  console.log("\nPASS — quarantine list and restore work end to end");
} finally {
  await browser.close();
}
