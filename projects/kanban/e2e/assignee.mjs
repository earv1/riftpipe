// Assignee e2e: the card pop-up's picker (everyone + this device's boards, free text allowed),
// the @assignee chip on the board card, unassign, and an assignee written by a peer/agent.
import { BOARD, launchBrowser, openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8181";
const base = `http://127.0.0.1:${PORT}/`;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const browser = await launchBrowser({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => d.accept());
  const column = (name) => p.locator(".column", { has: p.locator(".column-title", { hasText: name }) });
  const hasTitle = (t) => p.waitForFunction((t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t), t, { timeout: 8000 });
  const addIn = async (col, title) => { const i = column(col).locator(".add-card input"); await i.fill(title); await i.press("Enter"); await hasTitle(title); };
  const fsList = (path) => p.evaluate((path) => window.riftpipe.listDir(path), path);
  const fsRead = (path) => p.evaluate((path) => window.riftpipe.readFile(path), path);
  const rowHas = (id, text, present = true) => p.waitForFunction(
    async ([id, text, present]) => ((await window.riftpipe.readFile(`tickets/${id}/row.toml`)) ?? "").includes(text) === present,
    [id, text, present],
    { timeout: 8000 },
  );
  const chipText = () => p.locator(".card", { hasText: "assign me" }).locator(".assignee-chip").textContent({ timeout: 8000 });
  const openCard = async (title) => {
    await p.locator(".card .title-link", { hasText: title }).click();
    await p.waitForSelector(".drawer .detail-title", { timeout: 8000 });
  };
  const closeCard = async () => {
    await p.locator(".drawer-close").click();
    await p.waitForSelector(".drawer", { state: "detached", timeout: 8000 });
  };

  // Two boards on this device: the picker lists both, by name.
  await p.goto(base, { waitUntil: "load" });
  await openBoard(p);
  await p.locator(".new-board").click();
  await p.locator(".new-board-dialog input[name=board-name]").fill("Gamma");
  // Hold Gamma's sealed write in flight so we can check the URL before it can commit.
  await p.evaluate(() => {
    const encrypt = SubtleCrypto.prototype.encrypt;
    SubtleCrypto.prototype.encrypt = async function (algorithm, key, data) {
      const decoder = new TextDecoder();
      if (algorithm.additionalData && decoder.decode(algorithm.additionalData) === "riftpipe-secrets:riftboard:boards" &&
          JSON.parse(decoder.decode(data)).boards.some((board) => board.slug === "gamma")) {
        SubtleCrypto.prototype.encrypt = encrypt;
        await new Promise((resolve) => { window.releaseGammaSeal = resolve; });
      }
      return encrypt.call(this, algorithm, key, data);
    };
  });
  await p.locator(".new-board-dialog button[type=submit]").click();
  await p.waitForFunction(() => typeof window.releaseGammaSeal === "function", null, { timeout: 20000 });
  if (new URL(p.url()).searchParams.get("b") === "gamma") fail("Gamma's route was published before its board-list write committed");
  await p.evaluate(() => window.releaseGammaSeal());
  await p.waitForURL(/[?&]b=gamma/, { timeout: 20000 });
  console.log("✓ Gamma's route waits for the sealed board-list write");
  await p.goto(`${base}?b=${BOARD}`, { waitUntil: "load" });
  await openBoard(p);
  await addIn("Todo", "assign me");
  const tickets = await fsList("tickets");
  let id = null;
  for (const t of tickets) if ((await fsRead(`tickets/${t}/card.md`))?.startsWith("# assign me")) id = t;
  if (!id) fail(`couldn't find “assign me”'s ticket dir among ${JSON.stringify(tickets)}`);

  await openCard("assign me");
  const options = await p.$$eval(".drawer datalist option", (els) => els.map((e) => e.getAttribute("value")));
  if (JSON.stringify(options) !== JSON.stringify(["everyone", "Gamma", "My Board"])) fail(`picker options = ${JSON.stringify(options)}`);
  console.log("✓ the picker offers everyone + this device's boards");

  await p.locator(".drawer .assignee-input").fill("Gamma");
  await p.locator(".drawer .assignee-input").press("Enter");
  await rowHas(id, 'assignee = "Gamma"');
  await p.waitForFunction(() => document.querySelector(".drawer .assignee-chip")?.textContent?.includes("@Gamma"), null, { timeout: 8000 });
  console.log("✓ assigning writes assignee = \"Gamma\" to row.toml and shows the chip");

  // Free text: a session name that is no board.
  await p.locator(".drawer .assignee-input").fill("  pi riftpipe 2 ");
  await p.locator(".drawer .assignee-input").press("Enter");
  await rowHas(id, 'assignee = "pi riftpipe 2"');
  console.log("✓ free text assigns a name that is no board (trimmed)");

  // Picking a listed name (the browser's datalist pick: an insertReplacementText input) assigns at once.
  await p.locator(".drawer .assignee-input").evaluate((el) => {
    el.value = "everyone";
    el.dispatchEvent(new InputEvent("input", { inputType: "insertReplacementText", bubbles: true }));
  });
  await rowHas(id, 'assignee = "everyone"');
  console.log("✓ a name picked from the list assigns without Enter");
  await closeCard();
  await p.waitForFunction(
    () => [...document.querySelectorAll(".card")].find((c) => c.querySelector(".title")?.textContent?.trim() === "assign me")?.querySelector(".assignee-chip")?.textContent?.trim() === "@everyone",
    null,
    { timeout: 8000 },
  ).catch(async () => fail(`board card chip = ${JSON.stringify(await chipText())}`));
  console.log("✓ the board card shows @everyone");

  await openCard("assign me");
  await p.locator(".drawer .assignee-remove").click();
  await rowHas(id, "assignee", false);
  if (!(await fsRead(`tickets/${id}/row.toml`))?.includes('column = "Todo"')) fail("unassigning must not move the card");
  await closeCard();
  await p.waitForFunction(() => ![...document.querySelectorAll(".card")].some((c) => c.textContent?.includes("assign me") && c.querySelector(".assignee-chip")), null, { timeout: 8000 });
  console.log("✓ × unassigns: the field is deleted and the chip goes");

  // An agent's (or a peer's) card with an assignee, written straight into the tree.
  await p.evaluate(async () => {
    await window.riftpipe.writeFile("tickets/tk_assign01/row.toml", 'assignee = "unseen"\ncolumn = "Todo"\ndone = false\nposition = 9\n');
    await window.riftpipe.writeFile("tickets/tk_assign01/card.md", "# agent card\n");
  });
  await hasTitle("agent card");
  await p.waitForFunction(
    () => [...document.querySelectorAll(".card")].find((c) => c.querySelector(".title")?.textContent?.trim() === "agent card")?.querySelector(".assignee-chip")?.textContent?.trim() === "@unseen",
    null,
    { timeout: 8000 },
  ).catch(() => fail("agent card has no @unseen chip"));
  console.log("✓ an agent-written assignee shows on the card");

  console.log("\nPASS — assignee works");
} finally {
  await browser.close();
}
