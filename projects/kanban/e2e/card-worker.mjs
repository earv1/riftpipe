// Doing cards show who is on them and when they last wrote to them e2e (worker.ts): the author of
// the card's newest "started:" comment names the worker; the age is the newest of that author's
// comments and the card's history events carrying their name; the chip and age go when the card
// leaves Doing.
import { launchBrowser, openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8187";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const browser = await launchBrowser({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => d.accept());
  const MIN = 60_000;
  const stamp = (msAgo) => new Date(Date.now() - msAgo).toISOString().replace(/:/g, "-");
  const tile = (title) => p.locator(".card", { has: p.locator(".title", { hasText: title }) });
  const say = (id, msAgo, author, text) => p.evaluate(([path, text]) => window.riftpipe.writeFile(path, text), [`tickets/${id}/comments/${stamp(msAgo)}__${author}.md`, text]);
  const card = (id, title, column) => p.evaluate(async ([id, title, column]) => {
    await window.riftpipe.writeFile(`tickets/${id}/card.md`, `# ${title}\n`);
    await window.riftpipe.writeFile(`tickets/${id}/row.toml`, `column = "${column}"\ndone = ${column === "Done"}\nposition = 1\n`);
  }, [id, title, column]);
  /** Wait until `title`'s tile shows worker `who` and age `age` (exact .worker-chip / .worker-age text). */
  const shows = (title, who, age, what) => p.waitForFunction(([title, chip, age]) => {
    const t = [...document.querySelectorAll(".card")].find((c) => c.querySelector(".title")?.textContent?.trim() === title);
    return t?.querySelector(".worker-chip")?.textContent === chip && t?.querySelector(".worker-age")?.textContent === age;
  }, [title, `On it: ${who}`, `last wrote ${age}`], { timeout: TIMEOUT }).catch(() => fail(`${what}: “${title}” doesn't show ${who} · ${age}`));

  await p.goto(base, { waitUntil: "load" });
  await openBoard(p);
  await card("tk_work0001", "Agent card", "Doing");
  await card("tk_work0002", "Todo card", "Todo");
  await card("tk_work0003", "Nobody on it", "Doing");
  await tile("Agent card").waitFor({ timeout: TIMEOUT });
  await tile("Todo card").waitFor({ timeout: TIMEOUT });
  await tile("Nobody on it").waitFor({ timeout: TIMEOUT });

  await say("tk_work0001", 180 * MIN, "agent-a", "started: agent-a on it");
  await say("tk_work0001", 120 * MIN, "someone-else", "a note");
  await say("tk_work0002", 60 * MIN, "agent-a", "started: too early");
  await say("tk_work0003", 60 * MIN, "agent-a", "just a comment");
  await shows("Agent card", "agent-a", "3 h ago", "started 3 h ago");
  const chipTitle = await tile("Agent card").locator(".card-worker").getAttribute("title");
  if (!chipTitle || !chipTitle.startsWith("agent-a picked this up ")) fail(`card-worker title ${JSON.stringify(chipTitle)}`);
  console.log("✓ a Doing card shows who started it");

  await say("tk_work0001", 10 * MIN, "agent-a", "progress");
  await shows("Agent card", "agent-a", "10 min ago", "a newer comment by the worker");
  console.log("✓ the worker's newer comment updates the age");
  // That comment was written after the Todo and Nobody cards' ones, so the board has read those too.
  if (await tile("Todo card").locator(".card-worker").count()) fail("a Todo card must not show a worker chip");
  if (await tile("Nobody on it").locator(".card-worker").count()) fail("a Doing card with no \"started:\" comment must not show a worker chip");
  console.log("✓ Todo cards and Doing cards with no \"started:\" show no chip");

  const DEVICE = "feedface".repeat(8);
  await p.evaluate(([d, text]) => window.riftpipe.writeFile(`events/${d}.jsonl`, text), [DEVICE, JSON.stringify({ ts: new Date(Date.now() - 2 * MIN).toISOString(), device: DEVICE, kind: "card.edit", id: "tk_work0001", field: "title", value: "Agent card", author: "agent-a" }) + "\n"]);
  await shows("Agent card", "agent-a", "2 min ago", "a newer card event by the worker");
  console.log("✓ the worker's history events count as activity");

  await say("tk_work0001", 5 * MIN, "agent-b", "started: taking over");
  await shows("Agent card", "agent-b", "5 min ago", "a newer started: by another author");
  console.log("✓ the newest \"started:\" names the worker");

  await p.evaluate(() => window.riftpipe.writeFile("tickets/tk_work0001/row.toml", 'column = "Done"\ndone = true\nposition = 1\n'));
  await p.waitForFunction(() => {
    const t = [...document.querySelectorAll(".card")].find((c) => c.querySelector(".title")?.textContent?.trim() === "Agent card");
    return t != null && t.querySelector(".card-worker") === null;
  }, { timeout: TIMEOUT }).catch(() => fail("out of Doing: the card still shows a worker chip"));
  console.log("✓ out of Doing, no chip");

  console.log("\nPASS — Doing cards show who is on them");
} finally {
  await browser.close();
}
