// Card links find their board by its fingerprint (`fp=`, the first 8 hex of the board's topic), not only by
// the sender's slug (tk_3d6aad83). Browsers A and B each start a board named "Alpha" (slug alpha); B then joins
// A's Alpha, which it has to list as alpha-2. A card link from either one opens the right board on the other,
// whatever slug each gave it; a link to B's own Alpha says, on A, that A's alpha is a different board; a link
// without fp= (an older one) still finds the board by slug.
import { launchBrowser } from "./boards.mjs";
import { assertCleanCardLinkUrl, assertNoBoardLinkSecrets, cardLinkSecrets, recordCardLinkConsole, recordCardLinkHistory, redactCardLinkError } from "./card-link-security.mjs";

const PORT = process.env.PORT || "8191";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;

const step = async (name, fn) => {
  try {
    await fn();
  } catch (err) {
    throw new Error(`FAIL ${name}: ${redactCardLinkError(err)}`);
  }
};

const browser = await launchBrowser({ headless: true });
try {
  const ctxA = await browser.newContext({ permissions: ["clipboard-read", "clipboard-write"] });
  const ctxB = await browser.newContext({ permissions: ["clipboard-read", "clipboard-write"] });
  const consoleChecks = [ctxA, ctxB].map(recordCardLinkConsole);
  for (const ctx of [ctxA, ctxB]) await recordCardLinkHistory(ctx);
  const a = await ctxA.newPage();
  const b = await ctxB.newPage();
  const secrets = [];
  const dialogs = [];
  let pageErrors = 0;
  for (const p of [a, b]) {
    p.on("dialog", (d) => { dialogs.push(d.type()); void d.dismiss(); });
    p.on("pageerror", () => pageErrors++);
  }

  const column = (page, name) =>
    page.locator(".column", { has: page.locator(".column-title", { hasText: name }) });
  const hasTitle = (page, title) =>
    page.waitForFunction(
      (t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t),
      title,
      { timeout: TIMEOUT },
    );
  const addIn = async (page, col, title) => {
    const input = column(page, col).locator(".add-card input");
    await input.fill(title);
    await input.press("Enter");
    await hasTitle(page, title);
  };
  const drawerShows = (page, title) =>
    page.waitForFunction((t) => document.querySelector(".drawer .detail-title")?.value === t, title, { timeout: TIMEOUT });
  const drawerClosed = (page) => page.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  const closeDrawer = async (page) => {
    await page.locator(".drawer-close").click();
    await drawerClosed(page);
  };
  const params = (page) => new URL(page.url()).searchParams;
  const boardFp = (page) => page.evaluate(() => globalThis.riftpipe?.boardFingerprint?.() ?? null);
  const firstBoard = async (page, name) => {
    await page.goto(base, { waitUntil: "load" });
    await page.waitForSelector(".first-board input[name=board-name]", { timeout: TIMEOUT });
    await page.locator(".first-board input[name=board-name]").fill(name);
    await page.locator(".first-board button[type=submit]").click();
    await page.waitForSelector(".add-card input", { timeout: TIMEOUT });
  };
  /** Open card `title`, press Copy link, return what it copied; the drawer is closed again. */
  const copyLink = async (page, title) => {
    await page.locator(".card .title-link", { hasText: title }).click();
    await drawerShows(page, title);
    await page.locator(".drawer .copy-card-link").click();
    await page.waitForFunction(() => document.querySelector(".drawer .copy-card-link")?.textContent?.includes("Copied"), null, { timeout: TIMEOUT });
    const link = await page.evaluate(() => navigator.clipboard.readText());
    assertNoBoardLinkSecrets(link, "the clipboard", secrets);
    await assertCleanCardLinkUrl(page, secrets);
    await closeDrawer(page);
    return link;
  };
  /** The address bar names the board by this device's slug and holds no fp=. */
  const onBoard = async (page, slug) => {
    await page.waitForURL(new RegExp(`[?&]b=${slug}(&|$)`), { timeout: TIMEOUT });
    await assertCleanCardLinkUrl(page, secrets);
    if (params(page).has("fp")) throw new Error("fp= left in the address bar");
  };

  let ticketA = "";
  let fpA = "";
  let fpB = "";
  let idX = "";
  let linkX = "";

  await step("1 A and B each start a board named Alpha (slug alpha); the fingerprints differ", async () => {
    await firstBoard(a, "Alpha");
    await addIn(a, "Todo", "x1");
    // A's link gains its relay address after the board opens (`riftpipe:host-ticket`); B joins on that one.
    await a.waitForFunction(() => parseInt(globalThis.riftpipe?.boardLink?.()?.slice(128, 130) ?? "0", 16) > 0, null, {
      timeout: 40000,
    });
    secrets.push(await cardLinkSecrets(a));
    ticketA = secrets[0].ticket;
    fpA = (await boardFp(a)) ?? "";
    if (!/^[0-9a-f]{8}$/.test(fpA)) throw new Error("A did not report an 8-hex fingerprint");
    await firstBoard(b, "Alpha");
    await addIn(b, "Todo", "y1");
    secrets.push(await cardLinkSecrets(b));
    fpB = (await boardFp(b)) ?? "";
    if (!/^[0-9a-f]{8}$/.test(fpB)) throw new Error("B did not report an 8-hex fingerprint");
    if (fpA === fpB) throw new Error("two boards share a fingerprint");
    for (const page of [a, b]) await onBoard(page, "alpha");
  });

  await step("2 B joins A's Alpha: alpha is taken there, so B lists it as alpha-2", async () => {
    await b.goto(`${base}?b=alpha#${ticketA}`, { waitUntil: "load" });
    await b.waitForSelector(".add-board-dialog", { timeout: TIMEOUT });
    await b.waitForFunction(
      () => document.querySelector(".add-board-dialog input[name=board-slug]")?.value === "alpha-2",
      null,
      { timeout: TIMEOUT },
    );
    await b.locator(".add-board-dialog button[type=submit]").click();
    await onBoard(b, "alpha-2");
    await hasTitle(b, "x1");
    if ((await boardFp(b)) !== fpA) throw new Error("alpha-2 on B does not have A's fingerprint");
  });

  await step("3 A's Copy link names alpha and A's fingerprint", async () => {
    linkX = await copyLink(a, "x1");
    idX = new URL(linkX).searchParams.get("card") ?? "";
    if (!/^tk_[0-9a-f]{8}$/.test(idX)) throw new Error("A's copied link did not contain a valid card ID");
    if (linkX !== `${base}?b=alpha&fp=${fpA}&card=${idX}`) throw new Error("A's copied link did not match the expected card URL");
  });

  await step("4 on B, A's link opens A's board (alpha-2 there), not B's own alpha", async () => {
    await b.selectOption(".board-select", "b:alpha");
    await onBoard(b, "alpha");
    await hasTitle(b, "y1");
    await b.goto(linkX, { waitUntil: "load" });
    await drawerShows(b, "x1");
    await onBoard(b, "alpha-2");
    if (params(b).get("card") !== idX) throw new Error("card ID lost from B's address bar");
    if (await b.locator(".missing-board").count()) throw new Error("B says it doesn't have the board");
    await closeDrawer(b);
  });

  await step("5 B's Copy link for that card names alpha-2 and the same fingerprint; on A it opens A's alpha", async () => {
    const linkB = await copyLink(b, "x1");
    if (linkB !== `${base}?b=alpha-2&fp=${fpA}&card=${idX}`) throw new Error("B's copied link did not match the expected URL for A's card");
    await a.goto(linkB, { waitUntil: "load" });
    await drawerShows(a, "x1");
    await onBoard(a, "alpha");
    if (await a.locator(".missing-board").count()) throw new Error("A says it doesn't have the board");
    await closeDrawer(a);
  });

  await step("6 a link to B's own Alpha: A, whose alpha is another board, says it doesn't have it", async () => {
    await b.selectOption(".board-select", "b:alpha");
    await onBoard(b, "alpha");
    await hasTitle(b, "y1");
    if ((await boardFp(b)) !== fpB) throw new Error("B's alpha did not have its own fingerprint");
    const linkY = await copyLink(b, "y1");
    if (!linkY.startsWith(`${base}?b=alpha&fp=${fpB}&card=tk_`)) throw new Error("B's copied link did not match the expected URL for its own card");
    await a.goto(linkY, { waitUntil: "load" });
    await a.waitForSelector(".missing-board", { timeout: TIMEOUT });
    const msg = (await a.locator(".missing-board span").textContent())?.replace(/\s+/g, " ").trim();
    const want = "You don't have this link's board on this device: your board alpha is a different one. Ask its owner for an invite.";
    if (msg !== want) throw new Error("wrong missing-board message");
    await hasTitle(a, "x1"); // A's own alpha shows instead
    await a.waitForTimeout(1000);
    if (await a.locator(".drawer").count()) throw new Error("a drawer opened for another board's card");
    await assertCleanCardLinkUrl(a, secrets);
    if (params(a).has("card") || params(a).has("fp")) throw new Error("card= or fp= kept for a different board");
    await a.locator(".missing-board-dismiss").click();
    await a.waitForSelector(".missing-board", { state: "detached", timeout: TIMEOUT });
  });

  await step("7 only absent fp= falls back by slug; empty, malformed and duplicate fingerprints are invalid", async () => {
    await a.goto(`${base}?b=alpha&card=${idX}`, { waitUntil: "load" });
    await drawerShows(a, "x1");
    await closeDrawer(a);
    for (const fingerprint of ["fp=", "fp=NOTHEX12", `fp=${fpA}&fp=${fpA}`]) {
      await a.goto(`${base}?b=alpha&${fingerprint}&card=${idX}`, { waitUntil: "load" });
      const notice = a.locator(".missing-board span");
      await notice.waitFor({ timeout: TIMEOUT });
      if (!(await notice.textContent())?.includes("invalid board fingerprint")) throw new Error("missing invalid fingerprint message");
      if (await boardFp(a) !== null || await a.locator(".drawer").count()) throw new Error("an invalid fingerprint opened a board or card");
      if (params(a).has("card") || params(a).has("fp")) throw new Error("card= or fp= kept for an invalid link");
    }
    // On B, slug alpha is B's own board, which hasn't that card: the board shows, no drawer.
    await b.goto(`${base}?b=alpha&card=${idX}`, { waitUntil: "load" });
    await hasTitle(b, "y1");
    await b.waitForTimeout(500);
    if (await b.locator(".drawer").count()) throw new Error("a drawer opened on B's own alpha");
  });

  await step("8 a valid fingerprint resolves with a CLI-style slug; an unmatched one opens no same-ID card", async () => {
    // B's own alpha (the last board) has another card with the exact ID from A's link.
    await b.evaluate(async (id) => {
      await globalThis.riftpipe.writeFile(`tickets/${id}/row.toml`, 'column = "Todo"\ndone = false\nposition = 2\n');
      await globalThis.riftpipe.writeFile(`tickets/${id}/card.md`, "# Same ID on B's board\n");
    }, idX);
    await hasTitle(b, "Same ID on B's board");
    await b.goto(`${base}?b=MyBoard&fp=${fpA}&card=${idX}`, { waitUntil: "load" });
    await drawerShows(b, "x1");
    await onBoard(b, "alpha-2");
    await closeDrawer(b);

    await b.selectOption(".board-select", "b:alpha");
    await hasTitle(b, "Same ID on B's board");
    const unknown = ["00000000", "11111111", "ffffffff"].find((fp) => fp !== fpA && fp !== fpB);
    await b.goto(`${base}?b=MyBoard&fp=${unknown}&card=${idX}`, { waitUntil: "load" });
    const notice = b.locator(".missing-board span");
    await notice.waitFor({ timeout: TIMEOUT });
    if (!(await notice.textContent())?.includes("don't have this link's board")) throw new Error("missing unmatched fingerprint message");
    if (await boardFp(b) !== null || await b.locator(".drawer").count()) throw new Error("an unmatched fingerprint opened a board or card");
    if (params(b).has("card") || params(b).has("fp")) throw new Error("card= or fp= kept for an unmatched fingerprint");
  });

  await step("9 a colliding fingerprint names the candidates and selects neither, even with a matching slug", async () => {
    const ctx = await browser.newContext();
    consoleChecks.push(recordCardLinkConsole(ctx));
    try {
      // Seed only the local list; no need to mint real boards with colliding topics.
      await ctx.addInitScript(() => localStorage.setItem("riftboard:boards", JSON.stringify({
        version: 1,
        last: "alpha-2",
        boards: [
          { slug: "alpha", name: "Alpha", topic: "abcdef01" + "0".repeat(56), link: "test" },
          { slug: "alpha-2", name: "Alpha", topic: "abcdef01" + "1".repeat(56), link: "test" },
        ],
      })));
      const page = await ctx.newPage();
      await page.goto(`${base}?b=alpha&fp=abcdef01&card=${idX}`, { waitUntil: "load" });
      const notice = page.locator(".missing-board span");
      await notice.waitFor({ timeout: TIMEOUT });
      const text = (await notice.textContent()) ?? "";
      for (const part of ["ambiguous", "Alpha (alpha)", "Alpha (alpha-2)", "board list"]) {
        if (!text.includes(part)) throw new Error(`collision message lacks ${part}`);
      }
      const picker = page.locator(".board-select");
      if (await picker.inputValue() !== "") throw new Error("the board list selected a candidate");
      const labels = await picker.locator('option[value^="b:"]').allTextContents();
      if (labels.join("|") !== "Alpha (alpha)|Alpha (alpha-2)") throw new Error("the board list did not disambiguate the candidate labels");
      if (await boardFp(page) !== null || await page.locator(".drawer").count()) throw new Error("the collision opened a board or card");
      if (params(page).has("card") || params(page).has("fp")) throw new Error("card= or fp= kept after the collision");
    } finally {
      await ctx.close();
    }
  });

  for (const checkConsole of consoleChecks) checkConsole(secrets);
  for (const page of [a, b]) await assertCleanCardLinkUrl(page, secrets);
  if (dialogs.length) throw new Error(`unexpected dialogs: ${dialogs.join(" | ")}`);
  if (pageErrors) throw new Error(`${pageErrors} unexpected page error(s)`);
  console.log("OK link-fingerprint");
} catch (error) {
  throw new Error(redactCardLinkError(error));
} finally {
  await browser.close();
}
