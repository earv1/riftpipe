// Single-browser CRUD smoke over the TS domain layer (board.ts on the file API):
// seed → add → move + done (patch) → open detail → comment → reload persists.
import { launchBrowser, openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8140";
const base = `http://127.0.0.1:${PORT}/`;
const wait = (ms) => new Promise((r) => setTimeout(r, ms));
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };

const browser = await launchBrowser({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  await p.goto(base, { waitUntil: "load" });
  await openBoard(p, { timeout: 20000 });

  // Seed columns rendered (getBoard seeding via the file API).
  const cols = await p.$$eval(".column-title", (els) => els.map((e) => e.textContent?.trim()));
  if (!(cols.includes("TODO") || cols.includes("Todo"))) fail(`expected seeded columns, got ${JSON.stringify(cols)}`);
  console.log("✓ seeded board rendered:", JSON.stringify(cols));

  // Add a card in the first column.
  const input = p.locator(".add-card input").first();
  await input.fill("smoke card");
  await input.press("Enter");
  await p.waitForSelector(".card .title", { timeout: 8000 });
  const titles = await p.$$eval(".card .title", (els) => els.map((e) => e.textContent?.trim()));
  if (!titles.includes("smoke card")) fail(`card not added, got ${JSON.stringify(titles)}`);
  console.log("✓ addCard wrote card.md + row.toml (card visible)");

  // Done follows the column: drag the card into Done (patchCard column=Done sets done = true).
  await p.locator(".card", { hasText: "smoke card" }).dragTo(p.locator(".column", { has: p.locator(".column-title", { hasText: "Done" }) }));
  await p.waitForFunction(
    () => [...document.querySelectorAll(".card")].some((c) => c.classList.contains("done") && c.querySelector(".title")?.textContent?.trim() === "smoke card"),
    null,
    { timeout: 8000 },
  ).catch(async () => fail(`card not marked done, class=${await p.locator(".card", { hasText: "smoke card" }).getAttribute("class")}`));
  if (await p.locator(".card", { hasText: "smoke card" }).locator('input[type="checkbox"]').count()) fail("a tile has no done checkbox");
  console.log("✓ moved into Done (card shows done, no checkbox)");

  // Open the detail drawer and add a comment (addComment).
  await p.locator(".card .title-link", { hasText: "smoke card" }).click();
  await p.waitForSelector(".drawer .add-comment textarea", { timeout: 8000 });
  await p.locator(".drawer .add-comment textarea").fill("a smoke comment");
  await p.locator(".drawer .add-comment button").click();
  await p.waitForSelector(".drawer .comment-text", { timeout: 8000 });
  const ctext = await p.locator(".drawer .comment-text").first().textContent();
  if (!ctext?.includes("a smoke comment")) fail(`comment not shown, got ${ctext}`);
  console.log("✓ addComment wrote comments/<ts>__anon.md (comment visible)");
  const cts = (await p.locator(".drawer .comment-ts").first().textContent())?.trim();
  if (cts !== "just now") fail(`comment time should render relative ("just now"), got ${cts}`);
  console.log("✓ comment time renders relative:", cts);

  // Reload — everything persists (OPFS via the file API).
  await p.reload({ waitUntil: "load" });
  await p.waitForSelector(".card .title", { timeout: 20000 });
  const after = await p.$$eval(".card .title", (els) => els.map((e) => e.textContent?.trim()));
  if (!after.includes("smoke card")) fail(`card lost after reload, got ${JSON.stringify(after)}`);
  console.log("✓ persisted across reload");

  // The open card is in the URL (`card=`), so the reload reopened its drawer.
  await p.waitForSelector(".drawer .comment-text", { timeout: 8000 });
  const reopened = await p.locator(".drawer .detail-title").inputValue();
  if (reopened !== "smoke card") fail(`reload should reopen the card from card=, got ${JSON.stringify(reopened)}`);
  console.log("✓ reload reopened the card (card= in the URL)");

  // Delete the comment, then the card (deleteComment / deleteCard → deleteFile).
  p.on("dialog", (d) => d.accept());
  await p.locator(".drawer .comment-delete").click();
  await p.waitForSelector(".drawer .comments-empty", { timeout: 8000 });
  console.log("✓ deleteComment removed the comment");
  await p.locator(".drawer .card-delete").click();
  const noSmokeCard = () => !Array.from(document.querySelectorAll(".card .title")).some((e) => e.textContent?.trim() === "smoke card");
  await p.waitForFunction(noSmokeCard, null, { timeout: 8000 });
  console.log("✓ deleteCard removed the card");
  await p.reload({ waitUntil: "load" });
  await openBoard(p, { timeout: 20000 });
  await wait(1500);
  if (!(await p.evaluate(noSmokeCard))) fail("deleted card came back after reload");
  console.log("✓ delete persisted across reload");

  console.log("\nPASS — full CRUD works over the TS domain + file API");
} finally {
  await browser.close();
}
