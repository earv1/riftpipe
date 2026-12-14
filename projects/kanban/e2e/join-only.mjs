// Join-only e2e (tk_f088ac4d): a site whose config.json says {"newBoards": false} shows "Open a board link" instead
// of the first-board form and has no New board button, yet an invite link still joins, and the joined board and
// its card links reopen. Without a config.json (this preview serves none) the app is unchanged: browser A sees the
// first-board form and New board, and starts the board that browser B joins. B's config.json is served by a route.
import { launchBrowser, openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8192";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;

const step = async (name, fn) => {
  try {
    await fn();
  } catch (err) {
    console.error(`FAIL ${name}: ${err instanceof Error ? err.message : String(err)}`);
    process.exitCode = 1;
    throw err;
  }
};

const browser = await launchBrowser({ headless: true });
try {
  const ctxA = await browser.newContext();
  const ctxB = await browser.newContext();
  await ctxB.route("**/config.json", (route) =>
    route.fulfill({ status: 200, contentType: "application/json", body: '{"newBoards": false}' })
  );
  const a = await ctxA.newPage();
  const b = await ctxB.newPage();

  const hasTitle = (page, title) =>
    page.waitForFunction(
      (t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t),
      title,
      { timeout: TIMEOUT },
    );
  const noNewBoard = async (page) => {
    if (await page.locator(".new-board").count()) throw new Error("join-only page shows New board");
    if (await page.locator(".new-board-form").count()) throw new Error("join-only page shows a new-board form");
  };
  let invite = "";

  await step("1 no config.json: the first-board form and New board, unchanged", async () => {
    await a.goto(base, { waitUntil: "load" });
    await a.waitForSelector(".first-board input[name=board-name]", { timeout: TIMEOUT });
    const heading = await a.locator(".first-board h2").textContent();
    if (heading?.trim() !== "Name your first board") throw new Error(`first-board heading: ${heading}`);
    await a.waitForSelector(".topbar .new-board", { timeout: TIMEOUT });
    await openBoard(a);
    const input = a.locator(".column", { has: a.locator(".column-title", { hasText: "Todo" }) }).locator(".add-card input");
    await input.fill("hello");
    await input.press("Enter");
    await hasTitle(a, "hello");
    await a.waitForSelector(".topbar .new-board", { timeout: TIMEOUT });
    // The invite B joins must carry the host's relay address (`riftpipe:host-ticket`; card-links.mjs step 1).
    await a.waitForFunction(() => parseInt(globalThis.riftpipe?.boardLink?.()?.slice(128, 130) ?? "0", 16) > 0, null, {
      timeout: 40000,
    });
    invite = await a.evaluate(() => globalThis.riftpipe.shareLink());
    if (!invite.includes("#")) throw new Error("expected an invite with a link in the hash");
  });

  await step("2 config.json join-only: 'Open a board link', no first-board form, no New board", async () => {
    await b.goto(base, { waitUntil: "load" });
    await b.waitForSelector(".first-board .open-board-link input", { timeout: TIMEOUT });
    const heading = await b.locator(".first-board h2").textContent();
    if (heading?.trim() !== "Open a board link") throw new Error(`join-only heading: ${heading}`);
    if (await b.locator(".first-board input[name=board-name]").count()) throw new Error("join-only page shows the first-board form");
    await noNewBoard(b);
    if (!(await b.locator(".topbar .add-board").count())) throw new Error("join-only page lost Add board");
  });

  let cardUrl = "";
  await step("3 config.json join-only: an invite link still joins", async () => {
    await b.goto(invite, { waitUntil: "load" });
    await b.waitForSelector(".add-card input", { timeout: TIMEOUT });
    await hasTitle(b, "hello");
    await noNewBoard(b);
    await b.locator(".card .title-link", { hasText: "hello" }).click();
    await b.waitForURL(/[?&]card=tk_[0-9a-f]+(&|$)/, { timeout: TIMEOUT });
    cardUrl = b.url();
  });

  await step("4 config.json join-only: the joined board and its card link reopen", async () => {
    await b.goto(base, { waitUntil: "load" });
    await hasTitle(b, "hello");
    if (await b.locator(".first-board").count()) throw new Error("the joined board didn't reopen");
    await b.goto(cardUrl, { waitUntil: "load" });
    await b.waitForFunction(() => document.querySelector(".drawer .detail-title")?.value === "hello", null, { timeout: TIMEOUT });
    await noNewBoard(b);
  });

  console.log("join-only: ok");
} finally {
  await browser.close();
}
