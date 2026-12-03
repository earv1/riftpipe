// ".legacy-root/" quarantine e2e: files a pre-board-scoping version left behind
// are listed in a "Recovered files" panel and restored into the current board.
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

  // Restore all: the files go back to the tree root, which makes them an old root board. The
  // app never moves it on its own: a banner offers the move, into its own project "old-board"
  // (from "# Old board").
  await p.locator(".quarantine-restore-all").click();
  await p.waitForSelector(".quarantine-msg", { timeout: 8000 });
  const msg = await p.locator(".quarantine-msg").textContent();
  if (!msg?.includes("Restored 3 files")) fail(`restore message should say 3 files, got ${msg}`);
  const moved = () => p.evaluate(() => riftpipe.readFile("old-board/tickets/tk_quar0001/card.md"));
  await p.waitForSelector(".root-board-banner .migrate-root", { timeout: 20000 });
  await p.waitForTimeout(1500);
  if ((await moved()) !== null || (await p.evaluate(() => riftpipe.readFile("board.md"))) === null) {
    fail("the restored root board must stay put until the user asks to move it");
  }
  console.log("✓ the restored old board waits at the root, with a Move it into a project banner");
  await p.locator(".root-board-banner .migrate-root").click();
  await p.waitForSelector(".migrate-msg", { timeout: 8000 });
  const migrateMsg = await p.locator(".migrate-msg").textContent();
  if (!migrateMsg?.includes("Moved 1 card into project “old-board”")) fail(`migrate message = ${JSON.stringify(migrateMsg)}`);
  await p.waitForSelector(".root-board-banner", { state: "detached", timeout: 8000 }).catch(() => fail("the banner should be gone after the move"));
  if ((await moved()) !== "# Quarantined card\n") fail(`the card was not moved into old-board/, got ${JSON.stringify(await moved())}`);
  const oldBoard = await p.evaluate(() => riftpipe.readFile("old-board/board.md"));
  if (oldBoard !== "# Old board\n\n- Todo\n- Doing\n- Done\n") fail(`old-board/board.md = ${JSON.stringify(oldBoard)}`);
  if ((await p.evaluate(() => riftpipe.readFile("board.md"))) !== null) fail("the root board.md should be gone after the migration");
  if ((await p.evaluate(() => riftpipe.listDir("tickets"))).length) fail("root tickets/ should be empty after the migration");
  const mine = await p.evaluate(() => riftpipe.readFile("my-board/board.md"));
  if (!mine?.startsWith("# My Board\n")) fail(`this board's board.md must be untouched, got ${JSON.stringify(mine)}`);
  if (await p.locator(".quarantine-toggle").count()) fail("the Recovered files toggle should be gone (nothing left)");
  console.log("✓ Move it into a project → migrated into project old-board/; this board untouched");

  // Reload: the moved card persisted and nothing is quarantined any more.
  await p.reload({ waitUntil: "load" });
  await openBoard(p, { timeout: 20000 });
  if ((await moved()) !== "# Quarantined card\n") fail("the moved card was lost after reload");
  if (JSON.stringify(await p.evaluate(() => riftpipe.listQuarantine())) !== "[]") fail("listQuarantine should be empty");
  console.log("✓ the migrated card and an empty quarantine persist across reload");

  console.log("\nPASS — quarantine list, restore and migration work end to end");
} finally {
  await browser.close();
}
