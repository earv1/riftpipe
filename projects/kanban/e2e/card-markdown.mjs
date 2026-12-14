// Card markdown e2e: the description and comments render as sanitised markdown (code highlighted by a
// lazily loaded chunk), unsafe input stays inert, the CSP blocks a remote image, Edit shows the
// plain textarea and Esc / Done leave it.
import http from "node:http";
import { launchBrowser, openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8169";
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

// A tracker server that counts every hit (port 0 = random).
const hits = [];
const tracker = http.createServer((req, res) => {
  hits.push(req.url);
  res.writeHead(404);
  res.end();
});
await new Promise((r) => tracker.listen(0, "127.0.0.1", r));
const T = tracker.address().port;

const browser = await launchBrowser({ headless: true });
try {
  const context = await browser.newContext({ viewport: { width: 1280, height: 900 } });
  const requests = [];
  context.on("request", (req) => requests.push(req.url()));
  // Playwright reports a CSP-blocked request too (then fails it with "csp"); it never leaves the page.
  const cspBlocked = new Set();
  context.on("requestfailed", (req) => { if (req.failure()?.errorText === "csp") cspBlocked.add(req.url()); });
  const p = await context.newPage();
  p.on("dialog", (d) => void d.accept());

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
  const modalShows = (page, title) =>
    page.waitForFunction(
      (t) => document.querySelector("dialog.card-modal[open] .detail-title")?.value === t,
      title,
      { timeout: TIMEOUT },
    );
  const modalClosed = (page) => page.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });

  await step("1 no highlight chunk before a card is opened", async () => {
    await p.goto(base, { waitUntil: "load" });
    await openBoard(p);
    await addIn(p, "Todo", "md1");
    await p.waitForTimeout(500);
    const early = requests.filter((u) => u.includes("/assets/highlight-"));
    if (early.length) throw new Error(`highlight chunk loaded early: ${early.join(", ")}`);
  });

  await step("2 write markdown in Edit, then Done", async () => {
    await p.locator(".card .title-link", { hasText: "md1" }).click();
    await modalShows(p, "md1");
    await p.locator(".detail-edit").click();
    const md = [
      "# Heading one",
      "Some **bold** and `inline`.",
      "```rust\nfn main() { let x = 1; }\n```",
      "[evil](javascript:alert(1)) [ok](https://example.invalid/page)",
      `<img src="http://127.0.0.1:${T}/raw.png">`,
      `![remote](http://127.0.0.1:${T}/remote.png)`,
      "<script>window.__pwned = 1</script>",
    ].join("\n\n");
    await p.locator(".detail-description").fill(md);
    await p.locator(".detail-edit-done").click();
    await p.waitForSelector(".detail-description-view", { timeout: TIMEOUT });
  });

  await step("3 the view is rendered and sanitised", async () => {
    const view = p.locator(".detail-description-view");
    const h1 = await view.locator("h1").textContent();
    if (h1?.trim() !== "Heading one") throw new Error(`h1 is ${JSON.stringify(h1)}`);
    const strong = await view.locator("strong").textContent();
    if (strong?.trim() !== "bold") throw new Error(`strong is ${JSON.stringify(strong)}`);
    await view.locator("pre.md-code code.hljs .hljs-keyword").first().waitFor({ timeout: 10000 });
    await p.locator(".detail-description-box").focus();
    await p.keyboard.press("Tab");
    const codeFocus = await view.locator("pre.md-code").evaluate((el) => {
      const cs = getComputedStyle(el);
      return {
        active: el === document.activeElement,
        focusVisible: el.matches(":focus-visible"),
        outlineStyle: cs.outlineStyle,
        outlineWidth: cs.outlineWidth,
        outlineOffset: cs.outlineOffset,
      };
    });
    if (
      !codeFocus.active || !codeFocus.focusVisible ||
      codeFocus.outlineStyle !== "solid" || codeFocus.outlineWidth !== "2px" || codeFocus.outlineOffset !== "2px"
    ) {
      throw new Error(`Tab from the description should focus the code block with a visible ring: ${JSON.stringify(codeFocus)}`);
    }
    if (!requests.some((u) => /\/assets\/highlight-[^/]*\.js/.test(u))) throw new Error("no request to /assets/highlight-*.js");
    const n = (sel) => view.locator(sel).count();
    if ((await n('a[href^="javascript"]')) !== 0) throw new Error("a javascript: link rendered");
    // markdown-it's validateLink rejects javascript: outright, so it stays literal text, not a link.
    if ((await view.locator("a", { hasText: "evil" }).count()) !== 0) throw new Error("the javascript: link became an <a>");
    if (!(await view.textContent())?.includes("[evil](javascript:alert(1))")) throw new Error("the javascript: link isn't shown as text");
    if ((await n('a[href="https://example.invalid/page"][target="_blank"][rel~="noopener"]')) !== 1) throw new Error("the https link is missing or lacks target/rel");
    if ((await n("img")) !== 0) throw new Error("an <img> rendered");
    if ((await n(`a.md-remote-img[href="http://127.0.0.1:${T}/remote.png"]`)) !== 1) throw new Error("remote image isn't a plain link");
    if (!(await view.textContent())?.includes("<img src=")) throw new Error("raw <img> not shown as text");
    if ((await p.evaluate(() => window.__pwned)) !== undefined) throw new Error("script ran");
  });

  await step("4 CSP blocks a remote image", async () => {
    await p.evaluate((port) => {
      const i = new Image();
      i.src = `http://127.0.0.1:${port}/csp.png`;
      document.body.appendChild(i);
    }, T);
    await p.waitForTimeout(1500);
    if (hits.length) throw new Error(`tracker got hits: ${hits.join(", ")}`);
    if (!cspBlocked.has(`http://127.0.0.1:${T}/csp.png`)) throw new Error("the CSP didn't block the probe image");
    const bad = requests.filter((u) => u.includes(`127.0.0.1:${T}`) && !cspBlocked.has(u));
    if (bad.length) throw new Error(`requests went to the tracker: ${bad.join(", ")}`);
  });

  await step("5 Esc leaves Edit, a second Esc closes the modal", async () => {
    await p.locator(".detail-edit").click();
    await p.locator(".detail-description").waitFor({ timeout: TIMEOUT });
    await p.locator(".detail-description").press("Escape");
    await p.waitForSelector(".detail-description", { state: "detached", timeout: TIMEOUT });
    if (!(await p.locator("dialog.card-modal[open]").count())) throw new Error("the modal closed on the first Esc");
    await p.keyboard.press("Escape");
    await modalClosed(p);
  });

  await step("6 reload reopens the card, rendered", async () => {
    await p.locator(".card .title-link", { hasText: "md1" }).click();
    await modalShows(p, "md1");
    await p.reload({ waitUntil: "load" });
    await modalShows(p, "md1");
    if (!new URL(p.url()).searchParams.has("card")) throw new Error(`no card= in ${p.url()}`);
    await p.waitForSelector(".detail-description-view h1", { timeout: TIMEOUT });
  });

  await step("7 comments render markdown", async () => {
    await p.locator(".add-comment textarea").fill("use `x` and **y**");
    await p.locator(".add-comment button[type=submit]").click();
    await p.waitForSelector(".comment-text code", { timeout: TIMEOUT });
    const code = await p.locator(".comment-text code").first().textContent();
    const strong = await p.locator(".comment-text strong").first().textContent();
    if (code !== "x" || strong !== "y") throw new Error(`got code=${code} strong=${strong}`);
  });

  console.log("OK card-markdown");
} finally {
  await browser.close();
  tracker.close();
}
