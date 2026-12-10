// Card links e2e: opening a card puts it in the URL (`card=`), a reload or a fresh tab opens it,
// Back closes it, closing drops it; the All view's form; a missing card just shows the board.
// Share links: the address bar never holds the board's link (its secret) — a link arriving in
// the hash is stored, then dropped; "Copy link" copies `?b=<board>&card=<id>`, which opens the
// card on a device with the board and says so (creating nothing) on one without it.
import { launchBrowser } from "./boards.mjs";

const PORT = process.env.PORT || "8167";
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
  const ctxA = await browser.newContext({ permissions: ["clipboard-read", "clipboard-write"] });
  const ctxB = await browser.newContext();
  const ctxC = await browser.newContext();
  // Every URL the app puts in the address bar (push/replaceState), to check none holds a secret.
  for (const ctx of [ctxA, ctxB, ctxC]) {
    await ctx.addInitScript(() => {
      const seen = (globalThis.__urlsSet = []);
      for (const k of ["pushState", "replaceState"]) {
        const orig = history[k].bind(history);
        history[k] = (st, t, url) => {
          if (url !== undefined && url !== null) seen.push(String(url));
          return orig(st, t, url);
        };
      }
    });
  }
  const a = await ctxA.newPage();
  const b = await ctxB.newPage();
  const c = await ctxC.newPage();
  // No error dialog or page error may show anywhere in this test (a missing card or board included).
  const dialogs = [];
  const errors = [];
  for (const p of [a, b, c]) {
    p.on("dialog", (d) => { dialogs.push(`${d.type()}: ${d.message()}`); void d.dismiss(); });
    p.on("pageerror", (e) => errors.push(e.message));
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
  /** The address bar, and everything the app put there, never holds board link `t`. */
  const noSecret = async (page, t) => {
    const url = await page.evaluate(() => location.href);
    if (url.includes("#") || url.includes(t)) throw new Error(`the address bar holds a board link: ${url}`);
    const set = await page.evaluate(() => globalThis.__urlsSet);
    const bad = set.filter((u) => u.includes(t));
    if (bad.length) throw new Error(`the app put a board link in the URL: ${bad.join(" | ")}`);
  };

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
    ticket = (await boardLink(a)) ?? "";
    if (ticket.length < 2) throw new Error(`expected the hosted board's link, got ${JSON.stringify(ticket)}`);
    await noSecret(a, ticket);
    const before = await a.evaluate(() => history.length);

    await a.locator(".card .title-link", { hasText: "c1" }).click();
    await drawerShows(a, "c1");
    await a.waitForURL(/[?&]card=tk_[0-9a-f]+(&|$)/, { timeout: TIMEOUT });
    cardId = params(a).get("card");
    if (params(a).get("b") !== "alpha") throw new Error(`expected b=alpha kept, got ${a.url()}`);
    await noSecret(a, ticket);
    const after = await a.evaluate(() => history.length);
    if (after !== before + 1) throw new Error(`opening a card should push one entry (${before} → ${after})`);
    cardLink = a.url();
  });

  await step("2 reload opens the card", async () => {
    await a.reload({ waitUntil: "load" });
    await drawerShows(a, "c1");
    if (params(a).get("card") !== cardId) throw new Error(`card param lost on reload: ${a.url()}`);
  });

  await step("3 Back closes the card", async () => {
    await a.goBack({ waitUntil: "commit" });
    await drawerClosed(a);
    if (params(a).has("card")) throw new Error(`card param still there after Back: ${a.url()}`);
    if (params(a).get("b") !== "alpha") throw new Error(`board lost after Back: ${a.url()}`);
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
    if ((await btn.textContent())?.trim() !== "Copy link") throw new Error(`button reads ${await btn.textContent()}`);
    await btn.click();
    await a.waitForFunction(() => document.querySelector(".drawer .copy-card-link")?.textContent?.includes("Copied"), null, { timeout: TIMEOUT });
    const copied = await a.evaluate(() => navigator.clipboard.readText());
    if (copied !== `${base}?b=alpha&card=${cardId}`) throw new Error(`copied ${JSON.stringify(copied)}`);
    if (copied.includes(ticket)) throw new Error("the card link holds the board's secret");
    cardLink = copied;
    await a.waitForFunction(() => document.querySelector(".drawer .copy-card-link")?.textContent?.trim() === "Copy link", null, { timeout: 5000 });
    await a.locator(".drawer-close").click();
    await drawerClosed(a);
  });

  await step("7 a fresh browser opens an invite with a card: the link is stored, then dropped from the URL", async () => {
    await b.goto(`${base}?b=alpha&card=${cardId}#${ticket}`, { waitUntil: "load" });
    await drawerShows(b, "c1");
    if (params(b).get("card") !== cardId || params(b).get("b") !== "alpha") throw new Error(`card or board lost: ${b.url()}`);
    await noSecret(b, ticket);
    if ((await boardLink(b)) !== ticket) throw new Error("b isn't live on the invite's board");
    // Joining minted no board secret of B's own.
    if (await b.evaluate(() => globalThis.riftpipe.hostsOwnBoard())) throw new Error("B minted a board secret");
    await b.locator(".drawer-close").click();
    await drawerClosed(b);
    // A reload (no link in the URL now) opens the board from the stored link.
    await b.reload({ waitUntil: "load" });
    await hasTitle(b, "c2");
    await noSecret(b, ticket);
  });

  await step("7b a newer link for a board B joined, under another ?b=: it opens alpha and is stored", async () => {
    // The same board on another address: its secret and host id, no relay address.
    const other = ticket.slice(0, 128) + "00";
    if (other === ticket) throw new Error("the test link should differ from the invite");
    await b.goto(`${base}?b=elsewhere#${other}`, { waitUntil: "load" });
    await b.waitForURL(/[?&]b=alpha(&|$)/, { timeout: TIMEOUT });
    await hasTitle(b, "c1");
    await noSecret(b, other);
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
    // The invite's link again: stored back, so B syncs with A on it.
    await b.goto(`${base}?b=alpha#${ticket}`, { waitUntil: "load" });
    await b.waitForFunction((t) => globalThis.riftpipe.boardLink() === t, ticket, { timeout: TIMEOUT });
    await b.reload({ waitUntil: "load" });
    await hasTitle(b, "c2");
    await b.waitForFunction((t) => globalThis.riftpipe.boardLink() === t, ticket, { timeout: TIMEOUT });
  });

  await step("8 the copied card link opens the card on a device that has the board", async () => {
    await b.goto(cardLink, { waitUntil: "load" });
    await drawerShows(b, "c1");
    if (params(b).get("card") !== cardId) throw new Error(`card param lost: ${b.url()}`);
    await noSecret(b, ticket);
    await b.locator(".drawer-close").click();
    await drawerClosed(b);
  });

  await step("9 on a device without the board, the link says so and creates nothing", async () => {
    await c.goto(cardLink, { waitUntil: "load" });
    await c.waitForSelector(".missing-board", { timeout: TIMEOUT });
    const msg = (await c.locator(".missing-board span").textContent())?.replace(/\s+/g, " ").trim();
    if (msg !== "You don't have board alpha on this device. Ask its owner for an invite.") throw new Error(`message: ${JSON.stringify(msg)}`);
    await c.waitForTimeout(1000);
    if (await c.locator(".drawer").count()) throw new Error("a drawer opened without the board");
    if (await c.locator(".add-card").count()) throw new Error("a board was opened without the board");
    // No board secret minted (this browser hosts nothing).
    if (await c.evaluate(() => globalThis.riftpipe.hostsOwnBoard())) throw new Error("a board secret was minted");
    if (params(c).has("card")) throw new Error(`card param kept for a missing board: ${c.url()}`);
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
    if (params(a).get("view") !== "all" || params(a).has("b")) throw new Error(`expected the All view kept: ${a.url()}`);
    await a.reload({ waitUntil: "load" });
    await drawerShows(a, "c2");
    if (params(a).get("view") !== "all") throw new Error(`All view lost on reload: ${a.url()}`);
    await a.goBack({ waitUntil: "commit" });
    await drawerClosed(a);
    if (params(a).has("card") || params(a).get("view") !== "all") throw new Error(`after Back: ${a.url()}`);
  });

  await step("12 an old ?p= link still opens the board, and drops its link from the URL", async () => {
    await a.goto(`${base}?p=alpha#${ticket}`, { waitUntil: "load" });
    await a.waitForURL(/[?&]b=alpha(&|$)/, { timeout: TIMEOUT });
    await hasTitle(a, "c1");
    if (params(a).has("p")) throw new Error(`?p= kept: ${a.url()}`);
    await noSecret(a, ticket);
  });

  await step("13 a card opened while a pasted link waits (Add-board dialog): its URL doesn't copy the link", async () => {
    // A board this device doesn't have, proposed as alpha (taken): the dialog asks for a label.
    const rand = [...crypto.getRandomValues(new Uint8Array(32))].map((x) => x.toString(16).padStart(2, "0")).join("");
    const pasted = rand + ticket.slice(64, 128) + "00";
    await a.goto(`${base}?b=alpha`, { waitUntil: "load" });
    await hasTitle(a, "c1");
    await a.evaluate((t) => { location.hash = t; }, pasted);
    await a.waitForSelector(".add-board-dialog", { timeout: TIMEOUT });
    // The board behind the dialog (keyboard users reach it): open a card from it.
    await a.locator(".card .title-link", { hasText: "c1" }).dispatchEvent("click");
    await a.waitForFunction(() => new URLSearchParams(location.search).has("card"), null, { timeout: TIMEOUT });
    const set = await a.evaluate(() => globalThis.__urlsSet);
    const bad = set.filter((u) => u.includes(pasted));
    if (bad.length) throw new Error(`opening a card copied the pasted link into the URL: ${bad.join(" | ")}`);
    await a.locator(".drawer-close").click();
    await drawerClosed(a);
    await a.locator(".add-board-cancel").click();
    await a.waitForSelector(".add-board-dialog", { state: "detached", timeout: TIMEOUT });
    await noSecret(a, pasted);
    const listed = await a.locator(".board-select option").evaluateAll((os) => os.map((o) => o.value).filter((v) => v.startsWith("b:")));
    if (listed.join() !== "b:alpha") throw new Error(`a cancelled link was added: ${listed.join()}`);
  });

  await step("14 Back to an entry whose URL still holds a board link: the board opens, the link is dropped", async () => {
    await a.goto(`${base}?b=alpha`, { waitUntil: "load" });
    await hasTitle(a, "c1");
    // An entry an older version left (it kept the link in the URL), then one without it.
    await a.evaluate((t) => { history.pushState(null, "", `?b=alpha#${t}`); history.pushState(null, "", "?b=alpha"); }, ticket);
    await a.evaluate(() => { globalThis.__urlsSet.length = 0; });
    await a.goBack({ waitUntil: "commit" });
    await a.waitForFunction(() => location.hash === "", null, { timeout: TIMEOUT });
    if (params(a).get("b") !== "alpha") throw new Error(`board lost: ${a.url()}`);
    await hasTitle(a, "c1");
    await noSecret(a, ticket);
    // The goto loaded a fresh page: A hosts on a link with no address until its endpoint reaches the relay again
    // (`riftpipe:host-ticket`), so this compares the board (secret + host id), not step 1's relay address.
    if ((await boardLink(a))?.slice(0, 128) !== ticket.slice(0, 128)) throw new Error("a isn't live on alpha");
  });

  await step("15 ws mode (the native bridge): the room stays in the hash, and there is no Copy link", async () => {
    const w = await (await browser.newContext()).newPage();
    w.on("pageerror", (e) => errors.push(e.message));
    const room = "room" + Math.random().toString(16).slice(2, 8);
    await w.goto(`${base}?transport=ws#${room}`, { waitUntil: "load" });
    await w.waitForSelector(".add-card input", { timeout: TIMEOUT });
    await addIn(w, "Todo", "w1");
    await w.locator(".card .title-link", { hasText: "w1" }).click();
    await drawerShows(w, "w1");
    await w.waitForFunction(() => new URLSearchParams(location.search).has("card"), null, { timeout: TIMEOUT })
      .catch(async () => { throw new Error(`no card= in ${await w.evaluate(() => location.href)}`); });
    if (new URL(w.url()).hash !== `#${room}`) throw new Error(`the room left the URL: ${w.url()}`);
    if (await w.locator(".drawer .copy-card-link").count()) throw new Error("ws mode shows Copy link");
    await w.locator(".drawer-close").click();
    await drawerClosed(w);
    if (new URL(w.url()).hash !== `#${room}`) throw new Error(`the room left the URL after closing: ${w.url()}`);
    await w.context().close();
  });

  if (dialogs.length) throw new Error(`unexpected dialogs: ${dialogs.join(" | ")}`);
  if (errors.length) throw new Error(`page errors: ${errors.join(" | ")}`);
  console.log("OK card-links");
} finally {
  await browser.close();
}
