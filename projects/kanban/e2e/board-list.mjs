// Board list e2e: new board, switch, All view read-only, rename syncs, add with a clashing slug.
import { launchBrowser } from "./boards.mjs";

const PORT = process.env.PORT || "8165";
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
  const a = await ctxA.newPage();
  const b = await ctxB.newPage();

  const answersA = [];
  const answersB = [];
  a.on("dialog", (d) => d.type() === "prompt" ? d.accept(answersA.shift() ?? "") : d.accept());
  b.on("dialog", (d) => d.type() === "prompt" ? d.accept(answersB.shift() ?? "") : d.accept());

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
  const readShareLink = async (page) => {
    await page.locator(".share-btn").click();
    await page.waitForSelector(".share-link-input", { timeout: TIMEOUT });
    const link = await page.locator(".share-link-input").inputValue();
    await page.locator(".share-close").click();
    await page.waitForSelector(".share-dialog", { state: "detached", timeout: TIMEOUT });
    return link;
  };

  let alphaLink = "";
  let betaLink = "";

  await step("1", async () => {
    await a.goto(base, { waitUntil: "load" });
    await a.waitForSelector(".first-board input[name=board-name]", { timeout: TIMEOUT });
    await a.locator(".first-board input[name=board-name]").fill("Alpha");
    await a.locator(".first-board button[type=submit]").click();
    await a.waitForSelector(".add-card input", { timeout: TIMEOUT });
    await addIn(a, "Todo", "a1");
    alphaLink = await readShareLink(a);
    if (!alphaLink.includes("#")) throw new Error(`expected share link with hash, got ${alphaLink}`);
  });

  await step("2", async () => {
    await a.locator(".new-board").click();
    await a.waitForSelector(".new-board-dialog input[name=board-name]", { timeout: TIMEOUT });
    await a.locator(".new-board-dialog input[name=board-name]").fill("Beta");
    await a.locator(".new-board-dialog button[type=submit]").click();
    await a.waitForURL(/[?&]b=beta(&|#|$)/, { timeout: TIMEOUT });
    await a.waitForSelector(".add-card input", { timeout: TIMEOUT });
    await addIn(a, "Todo", "b1");
    await a.waitForFunction(
      () => {
        const opts = [...document.querySelectorAll(".board-select option")].map((o) => o.textContent?.trim());
        return opts.includes("Alpha") && opts.includes("Beta") && opts.includes("All boards");
      },
      null,
      { timeout: TIMEOUT },
    );
  });

  await step("3", async () => {
    await a.selectOption(".board-select", { label: "Alpha" });
    await a.waitForFunction(
      () => {
        const ts = [...document.querySelectorAll(".card .title")].map((e) => e.textContent?.trim());
        return ts.length === 1 && ts[0] === "a1";
      },
      null,
      { timeout: TIMEOUT },
    );

    await a.selectOption(".board-select", { label: "All boards" });
    await hasTitle(a, "a1");
    await hasTitle(a, "b1");
    await a.waitForFunction(
      () => {
        const cards = [...document.querySelectorAll(".card")];
        const b1 = cards.find((c) => c.querySelector(".title")?.textContent?.trim() === "b1");
        return Boolean(b1 && b1.classList.contains("readonly"));
      },
      null,
      { timeout: TIMEOUT },
    );

    await a.locator(".card.readonly", { hasText: "b1" }).click();
    await a.waitForURL(/[?&]b=beta(&|#|$)/, { timeout: TIMEOUT });
    await a.waitForSelector(".drawer .detail-title", { timeout: TIMEOUT });
    const detailTitle = await a.locator(".drawer .detail-title").inputValue();
    if (detailTitle !== "b1") throw new Error(`expected drawer title "b1", got ${JSON.stringify(detailTitle)}`);
    await a.locator(".drawer-close").click();
    await a.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  });

  await step("4", async () => {
    answersA.push("Beta Two");
    await a.locator(".rename-board").click();
    await a.waitForFunction(
      () => {
        const sel = document.querySelector(".board-select");
        if (!sel) return false;
        const opt = sel.options[sel.selectedIndex];
        return opt?.textContent?.trim() === "Beta Two";
      },
      null,
      { timeout: TIMEOUT },
    );
  });

  await step("5", async () => {
    betaLink = await readShareLink(a);
    await b.goto(betaLink, { waitUntil: "load" });
    await b.waitForURL(/[?&]b=beta(&|#|$)/, { timeout: TIMEOUT });
    await hasTitle(b, "b1");
    await b.waitForFunction(
      () => {
        const sel = document.querySelector(".board-select");
        if (!sel) return false;
        const opt = sel.options[sel.selectedIndex];
        return opt?.textContent?.trim() === "Beta Two";
      },
      null,
      { timeout: TIMEOUT },
    );
  });

  await step("6", async () => {
    // Only the live board syncs, so A must have Alpha open for B to fetch it.
    await a.selectOption(".board-select", { label: "Alpha" });
    await a.waitForURL(/[?&]b=alpha(&|#|$)/, { timeout: TIMEOUT });
    await hasTitle(a, "a1");

    const alphaHash = new URL(alphaLink).hash;
    await b.goto(`${base}?b=beta${alphaHash}`, { waitUntil: "load" });
    await b.waitForSelector(".add-board-dialog", { timeout: TIMEOUT });
    await b.waitForFunction(
      () => {
        const input = document.querySelector(".add-board-dialog input[name=board-slug]");
        return Boolean(input && input.value === "beta-2");
      },
      null,
      { timeout: TIMEOUT },
    );
    await b.locator(".add-board-dialog button[type=submit]").click();
    await b.waitForURL(/[?&]b=beta-2(&|#|$)/, { timeout: TIMEOUT });
    await hasTitle(b, "a1");
  });

  await step("7", async () => {
    await a.reload({ waitUntil: "load" });
    await a.waitForURL(/[?&]b=alpha(&|#|$)/, { timeout: TIMEOUT });
    await hasTitle(a, "a1");
    await a.waitForFunction(
      () => {
        const sel = document.querySelector(".board-select");
        if (!sel) return false;
        const opt = sel.options[sel.selectedIndex];
        return opt?.textContent?.trim() === "Alpha";
      },
      null,
      { timeout: TIMEOUT },
    );
  });

  console.log("OK board-list");
} finally {
  await browser.close();
}
