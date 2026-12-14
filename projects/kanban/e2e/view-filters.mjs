// View filters e2e (viewFilter.ts): several tags at once and tag exclusion, hidden columns and the search
// combine; they live in the URL (q, tag, notag, hide), so a reload, a link and Back keep the view; Clear filters.
import { BOARD, launchBrowser, openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8189";
const TIMEOUT = 20000;
const base = `http://127.0.0.1:${PORT}/`;
const fail = (m) => { console.error("FAIL:", m); process.exitCode = 1; throw new Error(m); };
const browser = await launchBrowser({ headless: true });
try {
  const p = await (await browser.newContext()).newPage();
  p.on("dialog", (d) => d.accept());
  const titles = () => p.$$eval(".card .title", (els) => els.map((e) => e.textContent?.trim()).sort());
  /** Wait until the board shows exactly `want` (any order). */
  const shows = async (want, what) => {
    const w = JSON.stringify([...want].sort());
    try {
      await p.waitForFunction(
        (w) => JSON.stringify([...document.querySelectorAll(".card .title")].map((e) => e.textContent?.trim()).sort()) === w,
        w,
        { timeout: TIMEOUT },
      );
    } catch {
      fail(`${what}: URL ${p.url()}, board shows ${JSON.stringify(await titles())}, want ${w}`);
    }
  };
  const write = (cards) => p.evaluate(async (cards) => {
    for (const [id, title, column, tags, description] of cards) {
      const tagLines = tags.map((t) => `tag-${t} = true\n`).join("");
      await window.riftpipe.writeFile(`tickets/${id}/row.toml`, `column = "${column}"\ndone = ${column === "Done"}\nposition = 1\n${tagLines}`);
      await window.riftpipe.writeFile(`tickets/${id}/card.md`, `# ${title}\n${description ? `\n${description}\n` : ""}`);
    }
  }, cards);

  const params = (k) => new URL(p.url()).searchParams.getAll(k);
  const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);
  const colNames = () => p.$$eval("main.columns .column-title", (els) => els.map((e) => e.textContent?.trim()));
  /** Wait until the board shows exactly the columns `want`, in order. */
  const waitColumns = async (want, what) => {
    const w = JSON.stringify(want);
    await p.waitForFunction((w) => JSON.stringify([...document.querySelectorAll("main.columns .column-title")].map((e) => e.textContent?.trim())) === w, w, { timeout: TIMEOUT })
      .catch(async () => fail(`${what}: columns ${JSON.stringify(await colNames())}, want ${w}`));
  };
  const search = p.locator(".board-search");
  const chip = (f) => p.locator(`.filter-chip[data-filter="${f}"]`);

  await p.goto(base, { waitUntil: "load" });
  // The first metadata write can trigger a board redraw. Capture the URL at that write so
  // the check cannot miss a late ?b= update between the initial redraw and openBoard returning.
  await p.evaluate(() => {
    const recordBoardInitUrl = (e) => {
      if (e.detail !== "riftpipe-board.toml") return;
      window.boardInitUrl = location.href;
      window.removeEventListener("riftpipe:file-changed", recordBoardInitUrl);
    };
    window.addEventListener("riftpipe:file-changed", recordBoardInitUrl);
  });
  await openBoard(p);
  const initUrl = await (await p.waitForFunction(() => window.boardInitUrl, null, { timeout: TIMEOUT })).jsonValue();
  if (new URL(initUrl).searchParams.get("b") !== BOARD) fail(`first board URL was not published before its metadata changed: ${initUrl}`);
  const [slug] = params("b");
  if (slug !== BOARD) fail(`expected the open board in the URL: ${p.url()}`);
  await p.evaluate((t) => window.riftpipe.writeFile("board.md", t), "# My Board\n\n- Todo\n- Doing\n- Review\n- Done\n");
  await write([
    ["tk_filter01", "Patch the auth bug", "Review", ["bug", "security"], ""],
    ["tk_filter02", "Rotate keys", "Todo", ["security"], ""],
    ["tk_filter03", "Fix layout", "Review", ["bug", "ui"], ""],
    ["tk_filter04", "Write docs", "Done", ["docs"], ""],
    ["tk_filter05", "Audit deps", "Doing", ["security", "ungroomed"], ""],
    ["tk_filter06", "Harden login", "Doing", ["security"], ""],
  ]);
  const ALL = ["Patch the auth bug", "Rotate keys", "Fix layout", "Write docs", "Audit deps", "Harden login"];
  await shows(ALL, "start");
  await waitColumns(["Todo", "Doing", "Review", "Done"], "start");
  // A filter change rewrites the current history entry: none of the changes below adds one.
  const historyLength = () => p.evaluate(() => history.length);
  const historyBefore = await historyLength();

  await p.selectOption(".tag-filter", "security");
  await shows(["Patch the auth bug", "Rotate keys", "Audit deps", "Harden login"], "#security");
  const securityChip = await chip("tag:security").elementHandle();
  await p.selectOption(".tag-filter", "bug");
  await shows(["Patch the auth bug"], "#security and #bug");
  if (!same(params("tag"), ["bug", "security"])) fail(`several tags: params("tag") = ${JSON.stringify(params("tag"))}`);
  console.log("✓ several tags at once: a card needs every one");

  await chip("tag:bug").click();
  await shows(["Patch the auth bug", "Rotate keys", "Audit deps", "Harden login"], "#bug dropped");
  if (!(await securityChip.evaluate((el) => el.isConnected))) fail("the #security chip should keep its DOM identity across the chip re-render");
  await p.selectOption(".tag-filter", "!ungroomed");
  await shows(["Patch the auth bug", "Rotate keys", "Harden login"], "#security without #ungroomed");
  if (!same(params("tag"), ["security"]) || !same(params("notag"), ["ungroomed"])) {
    fail(`tag exclusion: tag=${JSON.stringify(params("tag"))} notag=${JSON.stringify(params("notag"))}`);
  }
  console.log("✓ tag exclusion: without #ungroomed");

  await chip("tag:security").focus();
  await chip("notag:ungroomed").evaluate((el) => el.click());
  if (params("notag").length !== 0) fail(`dropping #ungroomed by its chip should clear notag: params("notag") = ${JSON.stringify(params("notag"))}`);
  if (!(await securityChip.evaluate((el) => el === document.activeElement))) fail("focus should stay on the #security chip after the #ungroomed chip is removed");
  await shows(["Patch the auth bug", "Rotate keys", "Audit deps", "Harden login"], "#ungroomed exclusion dropped");
  console.log("✓ dropping #ungroomed by its chip keeps the surviving chip's focus");

  await p.selectOption(".tag-filter", "!ungroomed");
  await shows(["Patch the auth bug", "Rotate keys", "Harden login"], "#security without #ungroomed");

  await p.locator(".column-filter summary").click();
  await p.locator('.column-filter input[data-column="Todo"]').uncheck();
  await shows(["Patch the auth bug", "Harden login"], "Todo hidden");
  await waitColumns(["Doing", "Review", "Done"], "Todo hidden");
  if ((await p.locator(".column-filter summary").textContent())?.trim() !== "Columns (1 hidden)") {
    fail(`column filter summary = ${JSON.stringify((await p.locator(".column-filter summary").textContent())?.trim())}`);
  }
  if (!same(params("hide"), ["Todo"])) fail(`hidden column: params("hide") = ${JSON.stringify(params("hide"))}`);
  await p.keyboard.press("Escape");
  const escaped = await p.locator(".column-filter").evaluate((d) => ({ open: d.open, focus: document.activeElement === d.querySelector("summary") }));
  if (escaped.open || !escaped.focus) fail(`Esc should close the Columns checklist and focus its summary: ${JSON.stringify(escaped)}`);
  console.log("✓ a hidden column leaves the board; Esc closes the checklist");

  await search.fill("login");
  await shows(["Harden login"], "“login”");
  await p.waitForFunction(() => new URLSearchParams(location.search).get("q") === "login", null, { timeout: TIMEOUT }).catch(() => fail(`the search should reach the URL: ${p.url()}`));
  if ((await p.locator(".board-search-status").textContent()) !== "1 card matches “login” with #security without #ungroomed") {
    fail(`status = ${JSON.stringify(await p.locator(".board-search-status").textContent())}`);
  }
  if ((await historyLength()) !== historyBefore) fail(`filter changes should add no history entry: history.length ${historyBefore} → ${await historyLength()}`);
  console.log("✓ the search combines with tags and hidden columns, and goes into the URL; no filter change adds a history entry");

  await p.reload({ waitUntil: "load" });
  await openBoard(p);
  await shows(["Harden login"], "after a reload");
  await waitColumns(["Doing", "Review", "Done"], "after a reload");
  if ((await search.inputValue()) !== "login") fail(`after a reload the search holds ${JSON.stringify(await search.inputValue())}`);
  if ((await chip("tag:security").count()) !== 1) fail("after a reload the #security chip should be there");
  if ((await chip("notag:ungroomed").count()) !== 1) fail("after a reload the not #ungroomed chip should be there");
  console.log("✓ a reload keeps the view");

  await p.goto(`${base}?b=${slug}&tag=docs`, { waitUntil: "load" });
  await openBoard(p);
  await shows(["Write docs"], "a link with tag=docs");
  await waitColumns(["Todo", "Doing", "Review", "Done"], "a link with tag=docs");
  if (!same(params("b"), [slug]) || !same(params("tag"), ["docs"]) || (await chip("tag:docs").count()) !== 1) {
    fail(`a link with tag=docs should keep the board and filter: ${p.url()}`);
  }
  if ((await search.inputValue()) !== "") fail(`a link with tag=docs: the search holds ${JSON.stringify(await search.inputValue())}`);
  console.log("✓ a link opens the view it names");

  const searchAtClick = await p.evaluate(() => {
    const input = document.querySelector(".board-search");
    input.value = "write";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    const search = location.search;
    document.querySelector(".card .title-link").click();
    return search;
  });
  if (new URLSearchParams(searchAtClick).has("q")) fail(`typing should stay debounced before the click: ${searchAtClick}`);
  await p.waitForSelector(".drawer", { timeout: TIMEOUT });
  await p.goBack({ waitUntil: "commit" });
  await p.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  await shows(["Write docs"], "Back from the card");
  if (!same(params("tag"), ["docs"])) fail(`Back from the card: params("tag") = ${JSON.stringify(params("tag"))}`);
  if (!same(params("q"), ["write"])) fail(`Back from the card should flush the pending search into the URL: params("q") = ${JSON.stringify(params("q"))}`);
  if ((await search.inputValue()) !== "write") fail(`Back from the card: the search holds ${JSON.stringify(await search.inputValue())}`);
  await p.goBack({ waitUntil: "commit" });
  await openBoard(p);
  if (!(params("q")[0] === "login" && same(params("tag"), ["security"]) && same(params("notag"), ["ungroomed"]) && same(params("hide"), ["Todo"]))) {
    fail(`Back to the earlier view: q=${JSON.stringify(params("q"))} tag=${JSON.stringify(params("tag"))} notag=${JSON.stringify(params("notag"))} hide=${JSON.stringify(params("hide"))}`);
  }
  await shows(["Harden login"], "Back to the earlier view");
  if ((await search.inputValue()) !== "login") fail(`Back to the earlier view: the search holds ${JSON.stringify(await search.inputValue())}`);
  console.log("✓ Back keeps each entry's filters");

  await p.locator(".clear-filters").click();
  await shows(ALL, "after Clear filters");
  await waitColumns(["Todo", "Doing", "Review", "Done"], "after Clear filters");
  if (["q", "tag", "notag", "hide"].some((k) => params(k).length > 0)) fail(`Clear filters left params: ${p.url()}`);
  if ((await p.locator(".clear-filters").count()) !== 0) fail("Clear filters should hide itself once there is nothing to clear");
  console.log("✓ Clear filters shows everything and empties the URL's filter");

  // A link to a board this browser lacks opens the last board instead, without the link's filter.
  await p.goto(`${base}?b=no-such-board&tag=docs`, { waitUntil: "load" });
  await openBoard(p);
  await shows(ALL, "a missing board's link");
  if (params("tag").length > 0 || (await chip("tag:docs").count()) !== 0) fail(`a missing board's filter should be dropped: ${p.url()}`);
  console.log("✓ a missing board's link opens the last board unfiltered");

  console.log("\nPASS — view filters work");
} finally {
  await browser.close();
}
