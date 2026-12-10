// Archive e2e (single browser): "Archive done cards" in the Done column moves every Done card's
// folder from tickets/<id>/ to archive/<id>/, the column shows "Archive (N)", the archive page
// (?archive=1) lists them newest first and searches them, a reload keeps it open, an archived card
// opens read-only in the card pop-up (from the archive page, ?b=<slug>&card=<id> and the All view's
// card=<slug>/<id>), and Reopen (on the page, and in the pop-up) brings a card back to the first column.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8179";
const base = `http://127.0.0.1:${PORT}/`;
const rnd = Math.random().toString(16).slice(2, 7);
const KEEP = `keep-${rnd}`;
const A = `alpha-${rnd}`;
const B = `bravo-${rnd}`;
const NOTE = `note-${rnd}`;
// Bravo's tag and image, so the read-only check covers the tag and attachment controls: ungroomed
// also brings "Mark groomed", a .png also Insert.
const TAG = "ungroomed";
const PIC = "pic.png";
// A valid 1×1 PNG.
const PNG = Buffer.from("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==", "base64");
const fail = (m) => { throw new Error(m); };
const column = (p, name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
const idOf = (p, title) => p.evaluate(async (t) => {
  for (const id of await window.riftpipe.listDir("tickets")) {
    const md = await window.riftpipe.readFile(`tickets/${id}/card.md`);
    if (md && md.split("\n")[0] === `# ${t}`) return id;
  }
  return null;
}, title);
const read = (p, path) => p.evaluate((path) => window.riftpipe.readFile(path), path);
const archiveTitles = (p) => p.$$eval(".archive-item .archive-title", (els) => els.map((e) => e.textContent?.trim()));
// Every control the read-only pop-up must not show.
const WRITE_CONTROLS = [".detail-edit", ".detail-description-add", ".add-comment", ".comment-delete", ".tag-input",
  ".tag-remove", ".groom-btn", ".attach-input", ".attachment-delete", ".attachment-insert", ".card-delete", ".sketch-toggle"];
/** The open pop-up is archived card `title`, read-only: label, Reopen, NOTE's comment, TAG and PIC,
 *  no write control. */
const expectReadOnly = async (dlg, title) => {
  await dlg.locator(".detail-archived").waitFor({ timeout: 20000 });
  await dlg.locator(".detail-reopen").waitFor({ timeout: 5000 });
  if ((await dlg.locator(".detail-title").inputValue()) !== title) fail(`the pop-up shows ${await dlg.locator(".detail-title").inputValue()}, not ${title}`);
  if ((await dlg.locator(".detail-title").getAttribute("readonly")) === null) fail("an archived card's title is editable");
  await dlg.locator(".comment-text", { hasText: NOTE }).waitFor({ timeout: 10000 });
  await dlg.locator(".detail-tags .tag-chip", { hasText: `#${TAG}` }).waitFor({ timeout: 10000 });
  await dlg.locator(".attachment-name", { hasText: PIC }).waitFor({ timeout: 10000 });
  for (const sel of WRITE_CONTROLS) if (await dlg.locator(sel).count()) fail(`the archived card shows ${sel}`);
};

const browser = await chromium.launch({ headless: true });
let code = 1;
try {
  const p = await (await browser.newContext()).newPage();
  const dialogs = [];
  p.on("dialog", (d) => { dialogs.push(d.message()); void d.accept(); });
  p.on("pageerror", (e) => console.log("pageerror:", e.message));
  await p.goto(base, { waitUntil: "load" });
  await openBoard(p, { timeout: 20000 });
  for (const t of [KEEP, A, B]) {
    const input = p.locator(".add-card input").first();
    await input.fill(t);
    await input.press("Enter");
    await p.locator(".card .title", { hasText: t }).waitFor({ timeout: 10000 });
  }
  // A comment, a tag and an image on bravo, to see in its archived pop-up.
  await p.locator(".card .title-link", { hasText: B }).click();
  await p.locator(".drawer .add-comment textarea").fill(NOTE);
  await p.locator(".drawer .add-comment button[type=submit]").click();
  await p.locator(".drawer .comment-text", { hasText: NOTE }).waitFor({ timeout: 10000 });
  await p.locator(".drawer .tag-input").fill(TAG);
  await p.locator(".drawer .tag-input").press("Enter");
  await p.locator(".drawer .tag-chip", { hasText: `#${TAG}` }).waitFor({ timeout: 10000 });
  await p.setInputFiles(".drawer .attach-input", { name: PIC, mimeType: "image/png", buffer: PNG });
  await p.locator(".drawer .attachment-name", { hasText: PIC }).waitFor({ timeout: 10000 });
  // The live card shows the controls the archived one must hide (the selectors are right).
  for (const sel of [".tag-remove", ".groom-btn", ".attachment-delete", ".attachment-insert"]) {
    if (!(await p.locator(`.drawer ${sel}`).count())) fail(`the live card shows no ${sel}`);
  }
  // Chrome holds an OPFS write in `<name>.crswap` until it closes: with a write of PIC held open,
  // the reopened pop-up still lists PIC alone, never the swap file (tk_4b1dad09).
  const swap = await p.evaluate(async (title) => {
    let id = null;
    for (const t of await window.riftpipe.listDir("tickets")) {
      if ((await window.riftpipe.readFile(`tickets/${t}/card.md`))?.split("\n")[0] === `# ${title}`) id = t;
    }
    const boards = await (await navigator.storage.getDirectory()).getDirectoryHandle(".boards");
    for await (const board of boards.values()) {
      const att = await board.getDirectoryHandle("tickets")
        .then((d) => d.getDirectoryHandle(id)).then((d) => d.getDirectoryHandle("attachments")).catch(() => null);
      if (!att) continue;
      window.__swapWrite = await (await att.getFileHandle("pic.png")).createWritable();
      await window.__swapWrite.write(new Uint8Array([1, 2, 3]));
      const names = [];
      for await (const name of att.keys()) names.push(name);
      return names;
    }
    return null;
  }, B);
  if (!swap?.includes(`${PIC}.crswap`)) fail(`precondition: no ${PIC}.crswap while a write is open: ${JSON.stringify(swap)}`);
  await p.keyboard.press("Escape");
  await p.locator("dialog.drawer").waitFor({ state: "detached", timeout: 5000 });
  await p.locator(".card .title-link", { hasText: B }).click();
  await p.locator(".drawer .attachment-name", { hasText: PIC }).waitFor({ timeout: 10000 });
  const listed = await p.locator(".drawer .attachment-name").allTextContents();
  if (JSON.stringify(listed.map((s) => s.trim())) !== JSON.stringify([PIC])) fail(`attachments during a write: ${JSON.stringify(listed)}`);
  await p.evaluate(() => window.__swapWrite.abort());
  console.log("✓ an in-flight attachment write's swap file isn't listed");
  await p.keyboard.press("Escape");
  await p.locator("dialog.drawer").waitFor({ state: "detached", timeout: 5000 });
  const done = column(p, "Done");
  for (const t of [A, B]) {
    await p.locator(".card", { hasText: t }).dragTo(done);
    await done.locator(".card", { hasText: t }).waitFor({ timeout: 10000 });
  }
  if (await p.locator(".archive-link").count()) fail("an empty archive shows a link");
  const idA = await idOf(p, A);
  const idB = await idOf(p, B);
  if (!idA || !idB) fail("couldn't find the Done cards' ids");
  console.log("✓ two cards in Done, no archive link yet");

  await done.locator(".archive-done").click();
  await p.locator(".archive-link", { hasText: "Archive (2)" }).waitFor({ timeout: 10000 });
  if (!dialogs.some((m) => /Archive the 2 cards in Done/.test(m))) fail(`no confirm before archiving (dialogs: ${JSON.stringify(dialogs)})`);
  for (const t of [A, B]) if (await p.locator(".card", { hasText: t }).count()) fail(`${t} is still on the board`);
  if (!(await p.locator(".card", { hasText: KEEP }).count())) fail("the Todo card left the board");
  for (const id of [idA, idB]) {
    if (!(await read(p, `archive/${id}/card.md`))?.startsWith("# ")) fail(`archive/${id}/card.md missing`);
    if ((await read(p, `tickets/${id}/card.md`)) !== null) fail(`tickets/${id}/card.md still there`);
    if (!(await read(p, `archive/${id}/row.toml`))?.includes('archived-at = "')) fail(`archive/${id}/row.toml has no archived-at`);
  }
  if (await done.locator(".archive-done").count()) fail("an empty Done column still offers to archive");
  console.log("✓ Archive done cards moved both folders to archive/ and shows Archive (2)");

  await p.locator(".archive-link").click();
  await p.locator(".archive-page").waitFor({ timeout: 10000 });
  if (!p.url().includes("archive=1")) fail(`the archive page isn't in the URL: ${p.url()}`);
  await p.locator(".archive-item").nth(1).waitFor({ timeout: 10000 });
  if (JSON.stringify(await archiveTitles(p)) !== JSON.stringify([B, A])) fail(`archive order: ${JSON.stringify(await archiveTitles(p))}`);
  console.log("✓ the archive page lists them newest first");

  await p.locator(".archive-search").fill("BRAVO");
  if (JSON.stringify(await archiveTitles(p)) !== JSON.stringify([B])) fail("search didn't narrow to bravo");
  await p.locator(".archive-search").fill("zzz-nothing");
  await p.locator(".archive-nomatch").waitFor({ timeout: 5000 });
  await p.locator(".archive-search").fill("");
  await p.locator(".archive-item").nth(1).waitFor({ timeout: 5000 });
  console.log("✓ search narrows and clears");

  await p.reload({ waitUntil: "load" });
  await p.locator(".archive-page").waitFor({ timeout: 20000 });
  await p.locator(".archive-item").nth(1).waitFor({ timeout: 20000 });
  console.log("✓ a reload keeps the archive page open");

  const dlg = p.locator("dialog.drawer");
  await p.locator(".archive-item", { hasText: B }).locator(".archive-open").click();
  await expectReadOnly(dlg, B);
  await dlg.locator(".card-history", { hasText: "archived the card" }).waitFor({ timeout: 20000 });
  const u = new URL(p.url());
  if (u.searchParams.get("card") !== idB || u.searchParams.get("archive") !== "1") fail(`the open archived card isn't in the URL: ${p.url()}`);
  await p.keyboard.press("Escape");
  await dlg.waitFor({ state: "detached", timeout: 5000 });
  await p.locator(".archive-page").waitFor({ timeout: 5000 });
  console.log("✓ an archived card opens read-only from the archive page (comment, history, no write controls)");

  const slug = u.searchParams.get("b");
  if (!slug) fail(`no b= in the URL: ${p.url()}`);
  await p.goto(`${base}?b=${slug}&card=${idB}`, { waitUntil: "load" });
  await expectReadOnly(dlg, B);
  console.log("✓ ?b=<slug>&card=<archived id> opens it read-only");
  await p.goto(`${base}?view=all&card=${encodeURIComponent(`${slug}/${idB}`)}`, { waitUntil: "load" });
  await expectReadOnly(dlg, B);
  console.log("✓ the All view's card=<slug>/<id> opens it read-only");
  await p.goto(`${base}?b=${slug}&archive=1`, { waitUntil: "load" });
  await p.locator(".archive-item").nth(1).waitFor({ timeout: 20000 });

  await p.locator(".archive-item", { hasText: A }).locator(".archive-reopen").click();
  await p.waitForFunction(() => document.querySelectorAll(".archive-item").length === 1, null, { timeout: 10000 });
  await p.waitForFunction((id) => window.riftpipe.readFile(`archive/${id}/card.md`).then((t) => t === null), idA, { timeout: 10000, polling: 200 });
  const row = await read(p, `tickets/${idA}/row.toml`);
  if (!row?.includes('column = "Todo"') || row.includes("archived-at")) fail(`reopened row.toml: ${JSON.stringify(row)}`);
  await p.locator(".archive-back").click();
  await p.locator(".add-card input").first().waitFor({ timeout: 10000 });
  if (p.url().includes("archive=")) fail(`closing left the archive in the URL: ${p.url()}`);
  await column(p, "Todo").locator(".card", { hasText: A }).waitFor({ timeout: 10000 });
  await p.locator(".archive-link", { hasText: "Archive (1)" }).waitFor({ timeout: 10000 });
  console.log("✓ Reopen brought alpha back to Todo; Archive (1)");

  await p.locator(".archive-link").click();
  await p.locator(".archive-item", { hasText: B }).locator(".archive-open").click();
  await expectReadOnly(dlg, B);
  await dlg.locator(".detail-reopen").click();
  await dlg.locator(".add-comment").waitFor({ timeout: 10000 });
  if (await dlg.locator(".detail-archived").count()) fail("the reopened card still says archived");
  await p.keyboard.press("Escape");
  await dlg.waitFor({ state: "detached", timeout: 5000 });
  await p.locator(".archive-empty").waitFor({ timeout: 10000 });
  await p.locator(".archive-back").click();
  await column(p, "Todo").locator(".card", { hasText: B }).waitFor({ timeout: 10000 });
  await p.waitForFunction(() => document.querySelectorAll(".archive-link").length === 0, null, { timeout: 10000 });
  console.log("✓ Reopen in the pop-up made bravo editable and brought it back to Todo; the archive is empty");

  console.log("PASS: archive, search, read-only card and links, reload, reopen");
  code = 0;
} catch (e) {
  console.log("FAIL:", e.message);
} finally {
  await browser.close();
}
process.exit(code);
