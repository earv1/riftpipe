// Subtasks and click-to-edit e2e: the description's task items render as checkboxes a writer
// ticks (only that line of card.md changes), progress shows on the tile and by the Subtasks
// heading, a click in the rendered description edits it near the click (not on a link, a box or
// after a drag-select), Enter on it edits, an empty one offers "Add a description…", the
// sanitiser keeps only the task checkbox input, and a tile shows staleness from the card's
// newest event (none in the Done column).
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8173";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;
const DAY = 86_400_000;

const fail = (msg) => {
  throw new Error(msg);
};
const step = async (name, fn) => {
  try {
    await fn();
    console.log(`✓ ${name}`);
  } catch (err) {
    console.error(`FAIL ${name}: ${err instanceof Error ? err.message : String(err)}`);
    process.exitCode = 1;
    throw err;
  }
};

const browser = await chromium.launch({ headless: true });
try {
  const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
  const p = await context.newPage();
  p.on("dialog", (d) => void d.accept());
  const column = (name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
  const tile = (title) => p.locator(".card", { has: p.locator(".title", { hasText: title }) });
  const view = p.locator(".detail-description-view");
  const editing = () => p.locator("textarea.detail-description").count();
  const cardMd = (id) => p.evaluate((id) => window.riftpipe.readFile(`tickets/${id}/card.md`), id);
  const until = async (what, fn) => {
    const end = Date.now() + TIMEOUT;
    while (Date.now() < end) {
      if (await fn()) return;
      await p.waitForTimeout(100);
    }
    fail(`timed out waiting for ${what}`);
  };
  let id = "";

  await step("1 an empty description offers Add a description…, which opens the editor", async () => {
    await p.goto(base, { waitUntil: "load" });
    await openBoard(p);
    const input = column("Todo").locator(".add-card input");
    await input.fill("sub1");
    await input.press("Enter");
    await tile("sub1").waitFor({ timeout: TIMEOUT });
    await tile("sub1").locator(".title-link").click();
    await p.waitForURL(/card=/, { timeout: TIMEOUT });
    id = new URL(p.url()).searchParams.get("card").split(":").pop();
    await p.locator("button.detail-description-add", { hasText: "Add a description…" }).click();
    await p.locator("textarea.detail-description").waitFor({ timeout: TIMEOUT });
    await p.waitForFunction(() => document.activeElement?.classList.contains("detail-description"), null, { timeout: TIMEOUT });
  });

  const DESC = [
    "Intro with a [link](https://example.invalid/x) and some plain words here.",
    "",
    "## Subtasks",
    "",
    "- [ ] one",
    "- [x] two",
    "- [ ] three",
  ].join("\n");

  await step("2 task items render as enabled checkboxes; the heading and the tile show progress", async () => {
    await p.locator("textarea.detail-description").fill(DESC);
    await p.locator("textarea.detail-description").press("Escape");
    await view.waitFor({ timeout: TIMEOUT });
    const boxes = view.locator("input.md-task-box");
    if ((await boxes.count()) !== 3) fail(`want 3 boxes, got ${await boxes.count()}`);
    if (await boxes.nth(0).isDisabled()) fail("a writer's box is disabled");
    if ((await boxes.nth(0).getAttribute("aria-label")) !== "one") fail(`box name ${await boxes.nth(0).getAttribute("aria-label")}`);
    if (!(await boxes.nth(1).isChecked())) fail("two isn't ticked");
    await view.locator('.md-subtasks-heading [role=img][aria-label="1 of 3 subtasks done"]').waitFor({ timeout: TIMEOUT });
    await tile("sub1").locator('.subtask-progress[aria-label="1 of 3 subtasks done"]').waitFor({ timeout: TIMEOUT });
    const count = (await tile("sub1").locator(".subtask-count").textContent())?.trim();
    if (count !== "1/3") fail(`tile count ${count}`);
  });

  await step("3 ticking a box changes only that line, through the live save, without entering edit mode", async () => {
    await view.locator("input.md-task-box").nth(0).click();
    await until("one ticked in card.md", async () => (await cardMd(id))?.includes("- [x] one"));
    if (await editing()) fail("ticking a box entered edit mode");
    const md = await cardMd(id);
    if (md !== `# sub1\n\n${DESC.replace("- [ ] one", "- [x] one")}\n`) fail(`card.md is ${JSON.stringify(md)}`);
    await tile("sub1").locator('.subtask-progress[aria-label="2 of 3 subtasks done"]').waitFor({ timeout: TIMEOUT });
    await view.locator('.md-subtasks-heading [aria-label="2 of 3 subtasks done"]').waitFor({ timeout: TIMEOUT });
    await view.locator("input.md-task-box").nth(1).click(); // untick "two"
    await until("two unticked in card.md", async () => (await cardMd(id))?.includes("- [ ] two"));
    if (await editing()) fail("unticking a box entered edit mode");
  });

  await step("3b a tick racing a synced edit not yet loaded keeps both; two quick ticks both land", async () => {
    // A peer's edit lands in card.md (a new paragraph above the list, so the items move down a
    // line) and the reader ticks "three" before the view has reloaded it.
    const remote = (await cardMd(id)).replace("## Subtasks", "Remote line.\n\n## Subtasks");
    await p.evaluate(async ({ id, remote }) => {
      await window.riftpipe.writeFile(`tickets/${id}/card.md`, remote);
      document.querySelectorAll(".detail-description-view input.md-task-box")[2].click();
    }, { id, remote });
    await until("three ticked with the remote line kept", async () => {
      const md = await cardMd(id);
      return md?.includes("Remote line.") && md.includes("- [x] three");
    });
    const md = await cardMd(id);
    if (md !== remote.replace("- [ ] three", "- [x] three")) fail(`card.md is ${JSON.stringify(md)}`);
    await view.locator("p", { hasText: "Remote line." }).waitFor({ timeout: TIMEOUT });
    // Two ticks in a row, the second before the first is written: neither undoes the other.
    await p.evaluate(() => {
      const box = (i) => document.querySelectorAll(".detail-description-view input.md-task-box")[i];
      box(1).click(); // tick "two" (the view re-renders at once)
      box(2).click(); // untick "three"
    });
    await until("two ticked and three unticked", async () => {
      const md = await cardMd(id);
      return md?.includes("- [x] two") && md.includes("- [ ] three");
    });
    await p.waitForTimeout(500); // a reload of older text would show here
    const after = await cardMd(id);
    if (after !== remote.replace("- [ ] two", "- [x] two")) fail(`card.md is ${JSON.stringify(after)}`);
    const checked = await view.locator("input.md-task-box").evaluateAll((bs) => bs.map((b) => b.checked));
    if (JSON.stringify(checked) !== "[true,true,false]") fail(`boxes show ${JSON.stringify(checked)}`);
    if (await editing()) fail("ticking entered edit mode");
  });

  await step("3c Space ticks the focused box and the focus stays on it, so Space again unticks it", async () => {
    const focusedTask = () => p.evaluate(() => {
      const a = document.activeElement;
      return a?.matches(".detail-description-view input.md-task-box") ? a.dataset.task : null;
    });
    await view.locator("input.md-task-box").nth(2).focus();
    await p.keyboard.press("Space");
    await until("three ticked by Space", async () => (await cardMd(id))?.includes("- [x] three"));
    if ((await focusedTask()) !== "2") fail(`after the tick the focus is on task ${await focusedTask()}`);
    await p.keyboard.press("Space");
    await until("three unticked by Space", async () => (await cardMd(id))?.includes("- [ ] three"));
    if ((await focusedTask()) !== "2") fail(`after the untick the focus is on task ${await focusedTask()}`);
    if (await editing()) fail("Space on a box entered edit mode");
  });

  await step("4 a link click follows the link and doesn't edit", async () => {
    const popup = context.waitForEvent("page", { timeout: TIMEOUT });
    await view.locator("a", { hasText: "link" }).click();
    await (await popup).close();
    if (await editing()) fail("a link click entered edit mode");
  });

  await step("5 a drag that selects text doesn't edit", async () => {
    const para = view.locator("p").first();
    const box = await para.boundingBox();
    await p.mouse.move(box.x + 4, box.y + box.height / 2);
    await p.mouse.down();
    await p.mouse.move(box.x + 160, box.y + box.height / 2, { steps: 8 });
    await p.mouse.up();
    const selected = await p.evaluate(() => getSelection()?.toString() ?? "");
    if (!selected) fail("the drag selected nothing");
    if (await editing()) fail("a drag-select entered edit mode");
    await p.evaluate(() => getSelection()?.removeAllRanges());
  });

  await step("6 a click in the text edits with the caret near the click", async () => {
    const item = view.locator("li", { hasText: "three" });
    const box = await item.boundingBox();
    // Between "th" and "ree": find the x of that offset in the text node.
    const x = await item.evaluate((li) => {
      const text = [...li.childNodes].find((n) => n.nodeType === 3 && n.textContent.includes("three"));
      const r = document.createRange();
      const at = text.textContent.indexOf("three") + 2;
      r.setStart(text, at);
      r.setEnd(text, at + 1);
      return r.getBoundingClientRect().left + 1;
    });
    await p.mouse.click(x, box.y + box.height / 2);
    // The editor is focused (and its caret placed) on the next frame.
    await p.waitForFunction(() => document.activeElement?.classList.contains("detail-description"), null, { timeout: TIMEOUT });
    const caret = await p.locator("textarea.detail-description").evaluate((t) => [t.selectionStart, t.value.indexOf("three")]);
    if (Math.abs(caret[0] - (caret[1] + 2)) > 1) fail(`caret at ${caret[0]}, "three" at ${caret[1]}`);
  });

  await step("7 Esc stops editing and returns focus to the text; Enter on it edits again; Done editing stops", async () => {
    await p.keyboard.press("Escape");
    await view.waitFor({ timeout: TIMEOUT });
    await p.waitForFunction(() => document.activeElement?.classList.contains("detail-description-box"), null, { timeout: TIMEOUT });
    await p.keyboard.press("Enter");
    await p.waitForFunction(() => document.activeElement?.classList.contains("detail-description"), null, { timeout: TIMEOUT });
    const caret = await p.locator("textarea.detail-description").evaluate((t) => [t.selectionStart, t.value.length]);
    if (caret[0] !== caret[1]) fail(`Enter should put the caret at the end, got ${caret}`);
    await p.locator(".detail-edit-done").click();
    await view.waitFor({ timeout: TIMEOUT });
    if (!(await p.locator("dialog.card-modal[open]").count())) fail("the modal closed");
  });

  await step("8 the sanitiser keeps only a task checkbox input, always disabled, with no other attributes", async () => {
    const out = await p.evaluate(() => window.riftpipe.sanitizeMarkdownHtml([
      '<input type="text" class="md-task-box" value="x">',
      "<input>",
      '<input type="checkbox">',
      '<input type="checkbox" class="md-task-box" data-task="0" checked name="n" form="f" value="v" onclick="alert(1)" style="x" autofocus>',
      '<input type="checkbox" class="md-task-box" data-task="1">',
    ].join("")));
    const want = '<input type="checkbox" class="md-task-box" data-task="0" checked="" disabled=""><input type="checkbox" class="md-task-box" data-task="1" disabled="">';
    if (out !== want) fail(`sanitised to ${out}`);
  });

  await step("9 staleness: none when fresh, Nd after 2 days, stronger after 7, none in Done", async () => {
    await p.keyboard.press("Escape");
    await p.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
    const now = Date.now();
    const device = "feedface".repeat(8);
    const seed = [
      ["tk_stale0001", "five days", "Todo", 5],
      ["tk_stale0002", "ten days", "Doing", 10],
      ["tk_stale0003", "done long ago", "Done", 30],
      ["tk_stale0004", "one day", "Todo", 1],
      ["tk_stale0005", "nine days, then edited", "Todo", 9],
    ];
    await p.evaluate(async ({ seed, now, device, DAY }) => {
      const lines = [];
      for (const [id, title, column, days] of seed) {
        await window.riftpipe.writeFile(`tickets/${id}/card.md`, `# ${title}\n`);
        await window.riftpipe.writeFile(`tickets/${id}/row.toml`, `column = "${column}"\ndone = ${column === "Done"}\nposition = 50\n`);
        // Half a day more, so the whole days shown don't depend on when the store's clock ticked.
        lines.push(JSON.stringify({ ts: new Date(now - (days + 0.5) * DAY).toISOString(), device, kind: "card.create", id, column, title }));
      }
      // A recent edit of a long-created card: its newest event counts.
      lines.push(JSON.stringify({ ts: new Date(now - DAY / 2).toISOString(), device, kind: "card.edit", id: "tk_stale0005", field: "title", value: "nine days, then edited" }));
      await window.riftpipe.writeFile(`events/${device}.jsonl`, lines.join("\n") + "\n");
    }, { seed, now, device, DAY });
    await tile("ten days").locator(".stale.very").waitFor({ timeout: TIMEOUT });
    const five = tile("five days").locator(".stale");
    await five.waitFor({ timeout: TIMEOUT });
    if ((await five.locator("[aria-hidden=true]").textContent()) !== "5d") fail(`five days shows ${await five.textContent()}`);
    if (await five.evaluate((e) => e.classList.contains("very"))) fail("5 days is marked very stale");
    if ((await five.locator(".visually-hidden").textContent()) !== "no change for 5 days") fail("no accessible text");
    if ((await tile("ten days").locator("[aria-hidden=true]").textContent()) !== "10d") fail("ten days isn't 10d");
    if (await tile("done long ago").locator(".stale").count()) fail("a Done card shows staleness");
    if (await tile("one day").locator(".stale").count()) fail("a 1-day-old card shows staleness");
    if (await tile("sub1").locator(".stale").count()) fail("a fresh card shows staleness");
    if (await tile("nine days, then edited").locator(".stale").count()) fail("a recently edited card shows staleness");
  });

  console.log("OK subtasks");
} finally {
  await browser.close();
}
