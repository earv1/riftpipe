// Card links e2e: opening a card puts it in the URL (`card=`), a reload or a fresh tab opens it,
// Back closes it, closing drops it; the All view's form; a missing card just shows the board.
// Share links: the address bar never holds the board's link (its secret) — a link arriving in
// the hash is stored, then dropped; "Copy link" copies `?b=<board>&fp=<fingerprint>&card=<id>`, which opens the
// card on a device with the board and says so (creating nothing) on one without it.
import { launchBrowser } from "./boards.mjs";
import { assertCleanCardLinkHistory, assertCleanCardLinkUrl, assertNoBoardLinkSecrets, cardLinkSecrets, recordCardLinkConsole, recordCardLinkHistory, redactCardLinkError } from "./card-link-security.mjs";

const PORT = process.env.PORT || "8167";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;

const step = async (name, fn) => {
  try {
    await fn();
  } catch (err) {
    throw new Error(`FAIL ${name}: ${redactCardLinkError(err)}`);
  }
};

// Intercept only this invite's first seal; a reload or a retry can write it.
function interceptInviteSeal({ ticket, marker, fail, release, slug = "alpha" }) {
  if (sessionStorage.getItem(marker)) return;
  const encrypt = SubtleCrypto.prototype.encrypt;
  const decoder = new TextDecoder();
  SubtleCrypto.prototype.encrypt = async function (algorithm, key, data) {
    if (algorithm.additionalData && decoder.decode(algorithm.additionalData) === "riftpipe-secrets:riftboard:boards" &&
        JSON.parse(decoder.decode(data)).boards.some((entry) => entry.slug === slug && entry.link === ticket)) {
      sessionStorage.setItem(marker, "1");
      SubtleCrypto.prototype.encrypt = encrypt;
      if (fail) throw new Error("Synthetic board list seal failure");
      await new Promise((resolve) => {
        if (release) globalThis[release] = resolve;
      });
    }
    return encrypt.call(this, algorithm, key, data);
  };
}

// Keep the transaction active after its put succeeds, without stopping other browser tasks.
function holdBoardListCommit() {
  const put = IDBObjectStore.prototype.put;
  IDBObjectStore.prototype.put = function (...args) {
    const request = put.apply(this, args);
    const key = args[1];
    if (this.transaction.db.name !== "riftpipe-secrets" || this.name !== "vals" || key !== "riftboard:boards") return request;
    IDBObjectStore.prototype.put = put;
    request.addEventListener("success", () => {
      let held = true;
      globalThis.releaseBoardListCommit = () => { held = false; };
      this.transaction.addEventListener("complete", () => { globalThis.boardListCommitFinished = true; }, { once: true });
      const keepAlive = () => {
        if (held) this.get(key).addEventListener("success", keepAlive, { once: true });
      };
      keepAlive();
    }, { once: true });
    return request;
  };
}

const browser = await launchBrowser({ headless: true });
try {
  const ctxA = await browser.newContext({ permissions: ["clipboard-read", "clipboard-write"] });
  const ctxB = await browser.newContext();
  const ctxC = await browser.newContext();
  const consoleChecks = [ctxA, ctxB, ctxC].map(recordCardLinkConsole);
  for (const ctx of [ctxA, ctxB, ctxC]) await recordCardLinkHistory(ctx);
  const a = await ctxA.newPage();
  const b = await ctxB.newPage();
  const c = await ctxC.newPage();
  // No error dialog or page error may show anywhere in this test (a missing card or board included).
  const dialogs = [];
  let pageErrors = 0;
  for (const p of [a, b, c]) {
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
  const drawerShows = async (page, title) => {
    await page.waitForFunction(
      (t) => document.querySelector(".drawer .detail-title")?.value === t,
      title,
      { timeout: TIMEOUT },
    );
  };
  const drawerClosed = (page) => page.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  const params = (page) => new URL(page.url()).searchParams;
  const boardLink = (page) => page.evaluate(() => globalThis.riftpipe?.boardLink?.() ?? null);
  const secrets = [];
  const noSecret = (page) => assertCleanCardLinkUrl(page, secrets);

  let ticket = "";
  let cardLink = "";
  let cardId = "";

  await step("1 open a card: card= joins b=; the board link stays out of the URL", async () => {
    await a.goto(base, { waitUntil: "load" });
    await a.waitForSelector(".first-board input[name=board-name]", { timeout: TIMEOUT });
    await a.locator(".first-board input[name=board-name]").fill("Alpha");
    await a.locator(".first-board button[type=submit]").click();
    await a.waitForSelector(".add-card input", { timeout: TIMEOUT });
    await addIn(a, "Todo", "c1");
    await addIn(a, "Todo", "c2");
    // A link is hex(postcard((secret, EndpointAddr))): byte 64 counts the host's addresses. The board opens
    // before its endpoint reaches a relay, on a link with none (what step 7b builds as "another address"),
    // and the one with the relay address follows (`riftpipe:host-ticket`): take that one.
    await a.waitForFunction(() => parseInt(globalThis.riftpipe?.boardLink?.()?.slice(128, 130) ?? "0", 16) > 0, null, {
      timeout: 40000,
    });
    secrets.push(await cardLinkSecrets(a));
    ticket = secrets[0].ticket;
    await noSecret(a);
    const before = await a.evaluate(() => history.length);

    await a.locator(".card .title-link", { hasText: "c1" }).click();
    await drawerShows(a, "c1");
    await a.waitForURL(/[?&]card=tk_[0-9a-f]+(&|$)/, { timeout: TIMEOUT });
    cardId = params(a).get("card");
    if (params(a).get("b") !== "alpha") throw new Error("expected the address bar to keep b=alpha");
    await noSecret(a);
    const after = await a.evaluate(() => history.length);
    if (after !== before + 1) throw new Error(`opening a card should push one entry (${before} → ${after})`);
    cardLink = a.url();
  });

  await step("2 reload opens the card", async () => {
    await a.reload({ waitUntil: "load" });
    await drawerShows(a, "c1");
    if (params(a).get("card") !== cardId) throw new Error("card param lost on reload");
  });

  await step("3 Back closes the card", async () => {
    await a.goBack({ waitUntil: "commit" });
    await drawerClosed(a);
    if (params(a).has("card")) throw new Error("card param still there after Back");
    if (params(a).get("b") !== "alpha") throw new Error("board lost after Back");
    await hasTitle(a, "c2");
  });

  await step("4 Forward opens it again", async () => {
    await a.goForward({ waitUntil: "commit" });
    await drawerShows(a, "c1");
  });

  await step("5 closing drops card= without a new entry", async () => {
    const before = await a.evaluate(() => history.length);
    await a.locator(".drawer-close").click();
    await drawerClosed(a);
    await a.waitForFunction(() => !new URLSearchParams(location.search).has("card"), null, { timeout: TIMEOUT });
    const after = await a.evaluate(() => history.length);
    if (after !== before) throw new Error(`closing should replace the entry (${before} → ${after})`);
  });

  await step("6 Copy link copies the card's share link, with a short confirmation", async () => {
    await a.locator(".card .title-link", { hasText: "c1" }).click();
    await drawerShows(a, "c1");
    const btn = a.locator(".drawer .copy-card-link");
    if ((await btn.textContent())?.trim() !== "Copy link") throw new Error("the card button did not say Copy link");
    await btn.click();
    await a.waitForFunction(() => document.querySelector(".drawer .copy-card-link")?.textContent?.includes("Copied"), null, { timeout: TIMEOUT });
    const copied = await a.evaluate(() => navigator.clipboard.readText());
    const fp = await a.evaluate(() => globalThis.riftpipe.boardFingerprint());
    assertNoBoardLinkSecrets(copied, "the clipboard", secrets);
    if (!/^[0-9a-f]{8}$/.test(fp ?? "")) throw new Error("alpha did not report an 8-hex fingerprint");
    if (copied !== `${base}?b=alpha&fp=${fp}&card=${cardId}`) throw new Error("copied link did not match the expected card URL");
    await noSecret(a);
    cardLink = copied;
    await a.waitForFunction(() => document.querySelector(".drawer .copy-card-link")?.textContent?.trim() === "Copy link", null, { timeout: 5000 });
    await a.locator(".drawer-close").click();
    await drawerClosed(a);
  });

  await step("7 a fresh browser opens an invite with a card: the link is stored, then dropped from the URL", async () => {
    const marker = "firstInviteSealHeld";
    await b.addInitScript(interceptInviteSeal, { ticket, marker });
    await b.goto(`${base}?b=alpha&card=${cardId}#${ticket}`, { waitUntil: "load" });
    await b.waitForFunction((key) => sessionStorage.getItem(key) === "1", marker, { timeout: TIMEOUT });
    await b.reload({ waitUntil: "load" });
    const reopened = await b.waitForFunction(() => {
      if (document.querySelector(".first-board")) return "missing";
      return document.querySelector(".drawer .detail-title")?.value === "c1" ? "joined" : null;
    }, null, { timeout: TIMEOUT });
    if (await reopened.jsonValue() === "missing") throw new Error("reload during the first invite's sealed write lost the joined board");
    if (params(b).get("card") !== cardId || params(b).get("b") !== "alpha") throw new Error("card or board lost");
    await noSecret(b);
    if ((await boardLink(b)) !== ticket) throw new Error("b isn't live on the invite's board");
    // Joining minted no board secret of B's own.
    if (await b.evaluate(() => globalThis.riftpipe.hostsOwnBoard())) throw new Error("B minted a board secret");
    await b.locator(".drawer-close").click();
    await drawerClosed(b);
    // A reload (no link in the URL now) opens the board from the stored link.
    await b.reload({ waitUntil: "load" });
    await hasTitle(b, "c2");
    await noSecret(b);
  });

  await step("7a the first invite reports a failed seal and can be retried", async () => {
    const ctx = await browser.newContext();
    try {
      const checkConsole = recordCardLinkConsole(ctx);
      await recordCardLinkHistory(ctx);
      const page = await ctx.newPage();
      await page.addInitScript(interceptInviteSeal, { ticket, marker: "firstInviteSealFailed", fail: true });
      await page.goto(`${base}?b=alpha&card=${cardId}#${ticket}`, { waitUntil: "load" });
      const dialog = page.locator(".add-board-dialog");
      const error = await dialog.locator(".form-error").textContent({ timeout: TIMEOUT });
      if (!error?.includes("Synthetic board list seal failure")) throw new Error("the failed first seal was not reported");
      if (new URL(page.url()).hash !== `#${ticket}`) throw new Error("the failed seal removed the invite");
      if (await boardLink(page)) throw new Error("a failed seal opened the board");
      if (await dialog.getByRole("textbox", { name: "Link", exact: true }).isEditable()) {
        throw new Error("a route-bound retry let the user replace its invite");
      }
      const submit = dialog.getByRole("button", { name: "Add board" });
      const cancel = dialog.getByRole("button", { name: "Cancel" });
      const release = "releaseRetrySeal";
      const marker = "retrySealHeld";
      await page.evaluate(interceptInviteSeal, { ticket, marker, release });
      await submit.click();
      await page.waitForFunction((key) => sessionStorage.getItem(key) === "1", marker, { timeout: TIMEOUT });
      if (await cancel.isEnabled()) throw new Error("Cancel was enabled during a pending board save");
      if (await submit.isEnabled()) throw new Error("Add board could submit again during a pending save");
      await page.keyboard.press("Escape");
      if (!await dialog.isVisible()) throw new Error("Escape cancelled a pending board save");
      await page.locator(".add-board-backdrop").evaluate((backdrop) => backdrop.click());
      if (!await dialog.isVisible()) throw new Error("clicking the backdrop cancelled a pending board save");
      await page.evaluate(holdBoardListCommit);
      await page.evaluate((key) => globalThis[key](), release);
      await page.waitForFunction(() => typeof globalThis.releaseBoardListCommit === "function", null, { timeout: TIMEOUT });
      if (new URL(page.url()).hash !== `#${ticket}`) throw new Error("the invite was removed after put but before transaction commit");
      await page.evaluate(() => globalThis.releaseBoardListCommit());
      await drawerShows(page, "c1");
      if (params(page).get("b") !== "alpha") throw new Error("the failed seal left a board entry behind");
      await noSecret(page);
      checkConsole(secrets);
    } finally {
      await ctx.close();
    }
  });

  await step("7b a newer link for a board B joined, under another ?b=: it opens alpha and is stored", async () => {
    // The same board on another address: its secret and host id, no relay address.
    const other = ticket.slice(0, 128) + "00";
    if (other === ticket) throw new Error("the test link should differ from the invite");
    secrets.push({ ticket: other });
    await b.goto(`${base}?b=elsewhere#${other}`, { waitUntil: "load" });
    await b.waitForURL(/[?&]b=alpha(&|$)/, { timeout: TIMEOUT });
    await hasTitle(b, "c1");
    await noSecret(b);
    await b.waitForFunction((t) => globalThis.riftpipe.boardLink() === t, other, { timeout: TIMEOUT });
    const listed = await b.locator(".board-select option").evaluateAll((os) => os.map((o) => o.value).filter((v) => v.startsWith("b:")));
    if (listed.join() !== "b:alpha") throw new Error(`expected only alpha on B's list, got ${listed.join()}`);
    // Picking the same board keeps the link it is live on: no reconnect, no new entry.
    const before = await b.evaluate(() => history.length);
    await b.selectOption(".board-select", "b:alpha");
    await b.waitForTimeout(1000);
    if ((await boardLink(b)) !== other) throw new Error("picking alpha again reconnected on the old link");
    if ((await b.evaluate(() => history.length)) !== before) throw new Error("picking the live board pushed an entry");
    // A reload uses the stored (newer) link.
    await b.reload({ waitUntil: "load" });
    await hasTitle(b, "c2");
    await b.waitForFunction((t) => globalThis.riftpipe.boardLink() === t, other, { timeout: TIMEOUT });
    // Restore the original invite and reload while its sealed board-list write is still pending.
    // The new document must see the invite either in the URL or in the committed list.
    const search = b.locator(".board-search");
    await search.fill("c");
    await b.waitForFunction(() => new URLSearchParams(location.search).get("q") === "c", null, { timeout: TIMEOUT });
    const marker = "refreshedInviteSealHeld";
    await b.evaluate(interceptInviteSeal, { ticket, marker });
    await b.evaluate((invite) => { location.hash = invite; }, ticket);
    await b.waitForFunction((key) => sessionStorage.getItem(key) === "1", marker, { timeout: TIMEOUT });
    // Clearing Search writes its URL synchronously; the pending invite must survive that rewrite.
    await search.press("Escape");
    if (new URL(b.url()).hash !== `#${ticket}`) throw new Error("Search erased the pending refreshed invite");
    await b.reload({ waitUntil: "load" });
    await hasTitle(b, "c2");
    const restored = await boardLink(b);
    if (restored === other) throw new Error("reload during the sealed write reopened the alternate invite");
    if (restored !== ticket) throw new Error("reload during the sealed write did not open the original invite");
    await noSecret(b);
    // Once the hash is gone, a clean URL must reopen the committed original invite too.
    await b.reload({ waitUntil: "load" });
    await hasTitle(b, "c2");
    if (await boardLink(b) !== ticket) throw new Error("the restored invite was removed before it was durable");
  });

  await step("7c Back dismisses a stalled retry without cancelling its save", async () => {
    const ctx = await browser.newContext();
    try {
      await recordCardLinkHistory(ctx);
      const page = await ctx.newPage();
      await page.goto(`${base}?b=alpha`, { waitUntil: "load" });
      await page.locator(".first-board").waitFor({ timeout: TIMEOUT });
      await page.evaluate(interceptInviteSeal, { ticket, marker: "backFirstSealFailed", fail: true });
      await page.evaluate((invite) => { location.hash = invite; }, ticket);
      const dialog = page.locator(".add-board-dialog");
      await dialog.locator(".form-error").waitFor({ timeout: TIMEOUT });
      const marker = "backRetrySealHeld";
      const release = "releaseBackRetrySeal";
      await page.clock.install();
      await page.evaluate(interceptInviteSeal, { ticket, marker, release });
      await dialog.getByRole("button", { name: "Add board" }).click();
      await page.waitForFunction((key) => sessionStorage.getItem(key) === "1", marker, { timeout: TIMEOUT });
      await page.clock.fastForward(10_001);
      const saving = await dialog.getByText("Saving…", { exact: true }).isVisible();
      const reload = await dialog.getByRole("button", { name: "Reload", exact: true }).isVisible();
      if (await dialog.getByRole("button", { name: "Copy invite", exact: true }).isVisible()) throw new Error("a route-bound retry offered to copy a draft");
      if (!(await dialog.getByRole("textbox", { name: "Link", exact: true }).isDisabled())) throw new Error("a route-bound retry enabled the invite field during the save");
      await page.evaluate(() => window.addEventListener("popstate", () => { globalThis.backObserved = true; }, { once: true }));
      await page.goBack();
      await page.waitForFunction(() => globalThis.backObserved === true && !location.hash, null, { timeout: TIMEOUT });
      if (await dialog.isVisible()) throw new Error("Back left the stalled invite retry open");
      if (!saving || !reload) throw new Error("a stalled save did not offer Reload");
      if (await boardLink(page)) throw new Error("the superseded retry opened the board before saving");
      await page.evaluate(holdBoardListCommit);
      await page.evaluate((key) => globalThis[key](), release);
      await page.waitForFunction(() => typeof globalThis.releaseBoardListCommit === "function", null, { timeout: TIMEOUT });
      await page.evaluate(() => globalThis.releaseBoardListCommit());
      await page.waitForFunction(() => globalThis.boardListCommitFinished === true, null, { timeout: TIMEOUT });
      if (await boardLink(page)) throw new Error("the superseded retry opened the board after saving");
      await noSecret(page);
      await page.reload({ waitUntil: "load" });
      await hasTitle(page, "c1");
      if (await boardLink(page) !== ticket) throw new Error("navigation discarded the pending invite save");
    } finally {
      await ctx.close();
    }
  });

  await step("7d card and archive pushes carry Search without copying a held invite", async () => {
    await a.evaluate(async () => {
      const dir = "archive/tk_2450fdf1";
      await globalThis.riftpipe.writeFile(`${dir}/row.toml`, 'column = "Done"\ndone = true\nposition = 1\n');
      await globalThis.riftpipe.writeFile(`${dir}/card.md`, "# Archived fixture\n");
    });
    const alternate = ticket.slice(0, 128) + "00";
    const lostSearch = [];
    for (const [name, target] of [
      ["card", b.locator(".card .title-link", { hasText: "c1" })],
      ["archive", b.locator(".archive-link")],
    ]) {
      await b.goto(`${base}?b=alpha`, { waitUntil: "load" });
      await target.waitFor({ timeout: TIMEOUT });
      const marker = `${name}PushSealHeld`;
      await b.evaluate(interceptInviteSeal, { ticket: alternate, marker });
      await b.evaluate((invite) => { location.hash = invite; }, alternate);
      await b.waitForFunction((key) => sessionStorage.getItem(key) === "1", marker, { timeout: TIMEOUT });
      await b.locator(".board-search").fill("c1");
      await target.click();
      if (name === "card") await drawerShows(b, "c1");
      else await b.locator(".archive-page").waitFor({ timeout: TIMEOUT });
      if (params(b).get("q") !== "c1") lostSearch.push(name);
      await noSecret(b);
      // The next full navigation discards the held write, leaving the original invite stored.
    }
    if (lostSearch.length) throw new Error(`${lostSearch.join(" and ")} discarded the deferred Search`);
  });

  await step("7e Reload warns before discarding a stalled pasted invite and lets you copy it", async () => {
    const ctx = await browser.newContext({ permissions: ["clipboard-read", "clipboard-write"] });
    try {
      const checkConsole = recordCardLinkConsole(ctx);
      await recordCardLinkHistory(ctx);
      const page = await ctx.newPage();
      await page.goto(`${base}?b=alpha#${ticket}`, { waitUntil: "load" });
      await hasTitle(page, "c1");
      const secret = crypto.randomUUID().replaceAll("-", "").repeat(2);
      const other = secret + ticket.slice(64, 128) + "00";
      const draft = `${base}?b=beta#${other}`;
      secrets.push({ ticket: other, secret });
      await page.clock.install();
      await page.locator(".add-board").click();
      const dialog = page.getByRole("dialog", { name: "Add a board" });
      const linkInput = dialog.getByRole("textbox", { name: "Link", exact: true });
      await linkInput.fill(draft);
      await page.waitForFunction(() => document.querySelector('.add-board-dialog [name="board-slug"]')?.value === "beta", null, { timeout: TIMEOUT });
      const marker = "pastedInviteSealHeld";
      await page.evaluate(interceptInviteSeal, { ticket: other, marker, slug: "beta" });
      await dialog.getByRole("button", { name: "Add board", exact: true }).click();
      await page.waitForFunction((key) => sessionStorage.getItem(key) === "1", marker, { timeout: TIMEOUT });
      await page.clock.fastForward(10_001);
      const reload = dialog.getByRole("button", { name: "Reload", exact: true });
      let confirmation;
      page.once("dialog", async (prompt) => {
        confirmation = { type: prompt.type(), message: prompt.message() };
        await prompt.dismiss();
      });
      await reload.click();
      if (confirmation?.type !== "confirm" || !/discard.*invite/i.test(confirmation.message)) {
        throw new Error("Reload did not warn before discarding the pasted invite");
      }
      assertNoBoardLinkSecrets(confirmation.message, "the reload confirmation", secrets);
      if (await linkInput.inputValue() !== draft) throw new Error("dismissing Reload lost the pasted invite");
      if (!(await linkInput.evaluate((input) => input.readOnly && !input.disabled))) throw new Error("a stalled pasted invite must be read-only and enabled");
      await linkInput.press("ControlOrMeta+A");
      if (!(await linkInput.evaluate((input) => input === document.activeElement && input.selectionStart === 0 && input.selectionEnd === input.value.length))) {
        throw new Error("the pasted invite could not be selected for manual copying");
      }
      await dialog.getByRole("button", { name: "Copy invite", exact: true }).click();
      await dialog.getByText("Invite copied.", { exact: true }).waitFor({ timeout: TIMEOUT });
      if (await page.evaluate(() => navigator.clipboard.readText()) !== draft) throw new Error("Copy invite did not preserve the pasted link");
      await noSecret(page);
      page.once("dialog", (prompt) => void prompt.accept());
      await Promise.all([page.waitForEvent("load", { timeout: TIMEOUT }), reload.click()]);
      await hasTitle(page, "c1");
      if (await dialog.isVisible()) throw new Error("confirming Reload did not dismiss the stalled dialog");
      await noSecret(page);
      checkConsole(secrets);
    } finally {
      await ctx.close();
    }
  });

  await step("8 the copied card link opens the card on a device that has the board", async () => {
    await b.goto(cardLink, { waitUntil: "load" });
    await drawerShows(b, "c1");
    if (params(b).get("card") !== cardId) throw new Error("card param lost");
    await noSecret(b);
    await b.locator(".drawer-close").click();
    await drawerClosed(b);
  });

  await step("8b changing the search doesn't cancel a fingerprint link waiting for sync", async () => {
    const id = "tk_2450fdea";
    const title = "Arrives after search";
    const link = new URL(cardLink);
    link.searchParams.set("card", id);
    await b.goto(link.href, { waitUntil: "load" });
    await hasTitle(b, "c1");
    if (await b.locator(".drawer").count()) throw new Error("the not-yet-synced card opened early");
    await b.locator(".board-search").fill(title);
    await b.waitForURL((u) => u.searchParams.get("q") === title, { timeout: TIMEOUT });
    if (params(b).get("card") !== id) throw new Error("changing search dropped the pending card from the URL");

    // Publish from the host only after B has rewritten its URL, so the card must arrive via sync.
    await a.evaluate(async ({ id, title }) => {
      await globalThis.riftpipe.writeFile(`tickets/${id}/row.toml`, 'column = "Todo"\ndone = false\nposition = 9\n');
      await globalThis.riftpipe.writeFile(`tickets/${id}/card.md`, `# ${title}\n`);
    }, { id, title });
    await hasTitle(b, title);
    await drawerShows(b, title).catch(() => { throw new Error("the card synced but its pending drawer didn't open after search"); });
    await noSecret(b);
  });

  await step("9 on a device without the board, the link says so and creates nothing", async () => {
    await c.goto(cardLink, { waitUntil: "load" });
    await c.waitForSelector(".missing-board", { timeout: TIMEOUT });
    const msg = (await c.locator(".missing-board span").textContent())?.replace(/\s+/g, " ").trim();
    if (msg !== "You don't have board alpha on this device. Ask its owner for an invite.") throw new Error("wrong missing-board message");
    await c.waitForTimeout(1000);
    if (await c.locator(".drawer").count()) throw new Error("a drawer opened without the board");
    if (await c.locator(".add-card").count()) throw new Error("a board was opened without the board");
    // No board secret minted (this browser hosts nothing).
    if (await c.evaluate(() => globalThis.riftpipe.hostsOwnBoard())) throw new Error("a board secret was minted");
    if (params(c).has("card")) throw new Error("card param kept for a missing board");
    await c.locator(".missing-board-dismiss").click();
    await c.waitForSelector(".missing-board", { state: "detached", timeout: TIMEOUT });
    // No board was added either: the app's plain URL still asks for a first board.
    await c.goto(base, { waitUntil: "load" });
    await c.waitForSelector(".first-board", { timeout: TIMEOUT });
  });

  await step("10 a card the board doesn't have: the board shows, no dialog", async () => {
    await b.goto(`${base}?b=alpha&card=tk_00000000`, { waitUntil: "load" });
    await hasTitle(b, "c1");
    await b.waitForTimeout(500);
    if (await b.locator(".drawer").count()) throw new Error("a drawer opened for a missing card");
    // Another board's card (here: not on this browser's list) is dropped from the URL.
    await b.goto(`${base}?b=alpha&card=nope%2Ftk_1`, { waitUntil: "load" });
    await hasTitle(b, "c1");
    await b.waitForFunction(() => !new URLSearchParams(location.search).has("card"), null, { timeout: TIMEOUT });
    if (await b.locator(".drawer").count()) throw new Error("a drawer opened for another board's card");
  });

  await step("11 the All view names the card's board", async () => {
    await a.selectOption(".board-select", { label: "All boards" });
    await a.waitForURL(/[?&]view=all(&|$)/, { timeout: TIMEOUT });
    await a.locator(".card .title-link", { hasText: "c2" }).click();
    await drawerShows(a, "c2");
    await a.waitForURL(/[?&]card=alpha%2Ftk_[0-9a-f]+(&|$)/, { timeout: TIMEOUT });
    if (params(a).get("view") !== "all" || params(a).has("b")) throw new Error("expected the All view kept");
    await a.reload({ waitUntil: "load" });
    await drawerShows(a, "c2");
    if (params(a).get("view") !== "all") throw new Error("All view lost on reload");
    await a.goBack({ waitUntil: "commit" });
    await drawerClosed(a);
    if (params(a).has("card") || params(a).get("view") !== "all") throw new Error("Back did not restore the All view with no card");
  });

  await step("12 an old ?p= link still opens the board, and drops its link from the URL", async () => {
    await a.goto(`${base}?p=alpha#${ticket}`, { waitUntil: "load" });
    await a.waitForURL(/[?&]b=alpha(&|$)/, { timeout: TIMEOUT });
    await hasTitle(a, "c1");
    if (params(a).has("p")) throw new Error("?p= kept");
    await noSecret(a);
  });

  await step("13 a card opened while a pasted link waits (Add-board dialog): its URL doesn't copy the link", async () => {
    // A board this device doesn't have, proposed as alpha (taken): the dialog asks for a label.
    const rand = [...crypto.getRandomValues(new Uint8Array(32))].map((x) => x.toString(16).padStart(2, "0")).join("");
    const pasted = rand + ticket.slice(64, 128) + "00";
    secrets.push({ ticket: pasted, secret: rand });
    await a.goto(`${base}?b=alpha`, { waitUntil: "load" });
    await hasTitle(a, "c1");
    await a.evaluate((t) => { location.hash = t; }, pasted);
    await a.waitForSelector(".add-board-dialog", { timeout: TIMEOUT });
    // The board behind the dialog (keyboard users reach it): open a card from it.
    await a.locator(".card .title-link", { hasText: "c1" }).dispatchEvent("click");
    await a.waitForFunction(() => new URLSearchParams(location.search).has("card"), null, { timeout: TIMEOUT });
    await assertCleanCardLinkHistory(a, secrets);
    await a.locator(".drawer-close").click();
    await drawerClosed(a);
    await a.locator(".add-board-cancel").click();
    await a.waitForSelector(".add-board-dialog", { state: "detached", timeout: TIMEOUT });
    await noSecret(a);
    const listed = await a.locator(".board-select option").evaluateAll((os) => os.map((o) => o.value).filter((v) => v.startsWith("b:")));
    if (listed.join() !== "b:alpha") throw new Error(`a cancelled link was added: ${listed.join()}`);
  });

  await step("13b Back dismisses Add Board and rejects the actual route, not the invite's cached route", async () => {
    const secret = crypto.randomUUID().replaceAll("-", "").repeat(2);
    const invite = secret + ticket.slice(64, 128) + "00";
    secrets.push({ ticket: invite, secret });
    await a.goto(`${base}?b=alpha`, { waitUntil: "load" });
    await hasTitle(a, "c1"); // The malformed card link below names a real card in the live board.
    await a.evaluate(({ id, invite }) => {
      // Two same-document entries, as left by an old tab. Only the app's history writes are under test.
      History.prototype.pushState.call(history, null, "", `?b=alpha&fp=&card=${id}`);
      const oldURL = location.href;
      History.prototype.pushState.call(history, null, "", `?b=alpha#${invite}`);
      dispatchEvent(new HashChangeEvent("hashchange", { oldURL, newURL: location.href }));
    }, { id: cardId, invite });
    await a.waitForSelector(".add-board-dialog", { timeout: TIMEOUT });
    await a.goBack({ waitUntil: "commit" });
    await a.waitForSelector(".add-board-dialog", { state: "detached", timeout: TIMEOUT });
    await a.waitForSelector(".missing-board, .drawer", { timeout: TIMEOUT });
    if (await a.locator(".drawer").count()) throw new Error("the stale invite opened the live board's card");
    const notice = await a.locator(".missing-board span").textContent();
    if (!notice?.includes("invalid board fingerprint")) throw new Error("Back's invalid link was not rejected");
    if (params(a).has("card") || params(a).has("fp")) throw new Error("Back's rejected link kept card= or fp=");
    await noSecret(a);
  });

  await step("14 Back to an entry whose URL still holds a board link: the board opens, the link is dropped", async () => {
    await a.goto(`${base}?b=alpha`, { waitUntil: "load" });
    await hasTitle(a, "c1");
    // An entry an older version left (it kept the link in the URL), then one without it.
    // Bypass the recorder for the two entries created by the test, not by the app.
    await a.evaluate((t) => {
      History.prototype.pushState.call(history, null, "", `?b=alpha#${t}`);
      History.prototype.pushState.call(history, null, "", "?b=alpha");
    }, ticket);
    await a.goBack({ waitUntil: "commit" });
    await a.waitForFunction(() => location.hash === "", null, { timeout: TIMEOUT });
    if (params(a).get("b") !== "alpha") throw new Error("board lost");
    await hasTitle(a, "c1");
    await noSecret(a);
    // A hosts on a link with no address until its endpoint reaches the relay again. Compare the
    // board (secret + host id), not step 1's relay address.
    if ((await boardLink(a))?.slice(0, 128) !== ticket.slice(0, 128)) throw new Error("a isn't live on alpha");
  });

  await step("15 ws mode (the native bridge): the room stays in the hash, and there is no Copy link", async () => {
    const wsContext = await browser.newContext();
    consoleChecks.push(recordCardLinkConsole(wsContext));
    const w = await wsContext.newPage();
    w.on("pageerror", () => pageErrors++);
    const room = "room" + Math.random().toString(16).slice(2, 8);
    await w.goto(`${base}?transport=ws#${room}`, { waitUntil: "load" });
    await w.waitForSelector(".add-card input", { timeout: TIMEOUT });
    await addIn(w, "Todo", "w1");
    await w.locator(".card .title-link", { hasText: "w1" }).click();
    await drawerShows(w, "w1");
    await w.waitForFunction(() => new URLSearchParams(location.search).has("card"), null, { timeout: TIMEOUT })
      .catch(() => { throw new Error("no card= in the ws address bar"); });
    if (new URL(w.url()).hash !== `#${room}`) throw new Error("the room left the URL");
    if (await w.locator(".drawer .copy-card-link").count()) throw new Error("ws mode shows Copy link");
    const wsCardId = params(w).get("card");
    const wsCardLink = `${base}?transport=ws&b=board&card=${wsCardId}`;
    await w.goto(`${wsCardLink}#${room}`, { waitUntil: "load" });
    await drawerShows(w, "w1"); // Legacy (fingerprint-free) bridge links still open persisted cards.
    await w.locator(".drawer-close").click();
    await drawerClosed(w);
    if (new URL(w.url()).hash !== `#${room}`) throw new Error("the room left the URL after closing");
    for (const fingerprint of ["fp=", "fp=abcdef01"]) {
      await w.goto(`${wsCardLink}&${fingerprint}#${room}`, { waitUntil: "load" });
      await w.waitForSelector(".missing-board, .drawer", { timeout: TIMEOUT });
      if (await w.locator(".drawer, .add-card input").count()) throw new Error("a fingerprint link opened the bridge board or card");
      const notice = await w.locator(".missing-board span").textContent();
      if (!notice?.includes("invalid board fingerprint")) throw new Error("bridge fingerprint link was not rejected");
      if (params(w).has("card") || params(w).has("fp")) throw new Error("a rejected bridge link kept card= or fp=");
      if (new URL(w.url()).hash !== `#${room}`) throw new Error("rejecting the bridge link removed the room");
    }
    await w.context().close();
  });

  await step("16 synthetic clipboard failures and console leaks produce redacted diagnostics", async () => {
    const secret = "12".repeat(32);
    const topic = "ab".repeat(32);
    const ticket = secret + "34".repeat(33);
    const ctx = await browser.newContext();
    try {
      const checkConsole = recordCardLinkConsole(ctx);
      const page = await ctx.newPage();
      for (const [kind, value, label] of [
        ["secret", secret, "board secret"],
        ["topic", topic, "full board topic"],
        ["ticket", ticket, "board ticket"],
      ]) {
        let diagnostic;
        try {
          await step("synthetic clipboard failure", () => { throw new Error(`clipboard held ${value}`); });
        } catch (error) {
          diagnostic = error.message;
        }
        if (diagnostic !== "FAIL synthetic clipboard failure: clipboard held <redacted>") {
          throw new Error("the synthetic clipboard failure did not produce a redacted diagnostic");
        }

        await Promise.all([
          ctx.waitForEvent("console", { predicate: (m) => m.text().startsWith("synthetic console leak:"), timeout: TIMEOUT }),
          page.evaluate((v) => console.warn(`synthetic console leak: ${v}`), value),
        ]);
        let caught;
        try {
          checkConsole([{ [kind]: value }]);
        } catch (error) {
          caught = error.message;
        }
        if (caught !== `the browser console contains a ${label} (redacted)`) {
          throw new Error("the synthetic console leak did not produce a redacted diagnostic");
        }
      }
    } finally {
      await ctx.close();
    }
  });

  for (const checkConsole of consoleChecks) checkConsole(secrets);
  for (const page of [a, b, c]) await noSecret(page);
  if (dialogs.length) throw new Error(`unexpected dialogs: ${dialogs.join(" | ")}`);
  if (pageErrors) throw new Error(`${pageErrors} unexpected page error(s)`);
  console.log("OK card-links");
} catch (error) {
  throw new Error(redactCardLinkError(error));
} finally {
  await browser.close();
}
