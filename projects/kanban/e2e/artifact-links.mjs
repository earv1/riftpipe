// Artifact links e2e: in a card's rendered description and comments, a card id opens that card in
// place (same tab, no reload), never inside code; with board.md's `repo:` line,
// `PR #n` and a `Code:` line's commit hashes link to GitHub (https, new tab); without it they
// stay text.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";

const PORT = process.env.PORT || "8176";
const base = `http://127.0.0.1:${PORT}/`;
const TIMEOUT = 20000;
const REPO = "earv1/riftpipe";

const step = async (name, fn) => {
  try {
    await fn();
  } catch (err) {
    console.error(`FAIL ${name}: ${err instanceof Error ? err.message : String(err)}`);
    process.exitCode = 1;
    throw err;
  }
};

const browser = await chromium.launch({ headless: true });
try {
  const p = await (await browser.newContext({ viewport: { width: 1280, height: 900 } })).newPage();
  const errors = [];
  p.on("pageerror", (e) => errors.push(e.message));
  p.on("dialog", (d) => void d.accept());

  const column = (page, name) =>
    page.locator(".column", { has: page.locator(".column-title", { hasText: name }) });
  const hasTitle = (title) =>
    p.waitForFunction(
      (t) => [...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === t),
      title,
      { timeout: TIMEOUT },
    );
  const addIn = async (col, title) => {
    const input = column(p, col).locator(".add-card input");
    await input.fill(title);
    await input.press("Enter");
    await hasTitle(title);
  };
  const modalShows = (title) =>
    p.waitForFunction(
      (t) => document.querySelector("dialog.card-modal[open] .detail-title")?.value === t,
      title,
      { timeout: TIMEOUT },
    );
  const open = async (title) => {
    await p.locator(".card .title-link", { hasText: title }).click();
    await modalShows(title);
  };
  const close = async () => {
    await p.locator(".drawer-close").click();
    await p.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
  };
  const idOf = async (title) => {
    await open(title);
    const id = new URL(p.url()).searchParams.get("card");
    await close();
    return id;
  };
  const view = () => p.locator(".detail-description-view");

  let targetId = "";
  const sha = "2b83f78";
  const longSha = "c21a11b4f00d9e1a";

  await step("1 a card id in a description links to that card; PRs and commits stay text without a repo", async () => {
    await p.goto(base, { waitUntil: "load" });
    await openBoard(p);
    await addIn("Todo", "target");
    await addIn("Todo", "source");
    targetId = await idOf("target");
    await open("source");
    await p.locator(".detail-edit").click();
    await p.locator(".detail-description").fill(
      [`Blocked by ${targetId}.`, "", `Code: abc in \`${targetId}\``, "", "## Artifacts", `- Code: ${sha}, ${longSha}`, "- PR #123"].join("\n"),
    );
    await p.locator(".detail-edit-done").click();
    await view().waitFor({ timeout: TIMEOUT });
    const links = view().locator(`a.md-card-link[data-card="${targetId}"]`);
    if ((await links.count()) !== 1) throw new Error(`expected one card link (not in code), got ${await links.count()}`);
    const href = await links.getAttribute("href");
    if (href !== `/?b=my-board&card=${targetId}`) throw new Error(`card link href ${href}`);
    if (await links.getAttribute("target")) throw new Error("a card link opens a new tab");
    if ((await view().locator("code", { hasText: targetId }).count()) !== 1) throw new Error("the code span lost its id");
    if ((await view().locator('a[href*="github.com"]').count()) !== 0) throw new Error("GitHub links without a repo");
  });

  await step("2 clicking it opens the card in this tab, with no reload (switching cards: same history entry)", async () => {
    const marker = await p.evaluate(() => (window.__noReload = Math.random()));
    const before = await p.evaluate(() => history.length);
    await view().locator(`a.md-card-link[data-card="${targetId}"]`).click();
    await modalShows("target");
    if (new URL(p.url()).searchParams.get("card") !== targetId) throw new Error(`card= is not the target: ${p.url()}`);
    if ((await p.evaluate(() => window.__noReload)) !== marker) throw new Error("the page reloaded");
    if (p.context().pages().length !== 1) throw new Error("a new tab opened");
    if ((await p.evaluate(() => history.length)) !== before) throw new Error("switching cards pushed a history entry");
    await close();
    await open("source");
  });

  await step("3 a comment's card id links too", async () => {
    await p.locator(".add-comment textarea").fill(`see ${targetId}`);
    await p.locator(".add-comment button[type=submit]").click();
    const link = p.locator(`.comment-text a.md-card-link[data-card="${targetId}"]`);
    await link.waitFor({ timeout: TIMEOUT });
    await link.click();
    await modalShows("target");
    await close();
  });

  await step("4 with board.md's repo line, PR #n and Code: commit hashes link to GitHub", async () => {
    const md = await p.evaluate(() => globalThis.riftpipe.readFile("board.md"));
    await p.evaluate((t) => globalThis.riftpipe.writeFile("board.md", t), md.replace(/^(# .*\n)/, `$1\nrepo: ${REPO}\n`));
    await p.reload({ waitUntil: "load" });
    await hasTitle("source");
    await open("source");
    await view().waitFor({ timeout: TIMEOUT });
    const want = [
      [`https://github.com/${REPO}/commit/${sha}`, sha],
      [`https://github.com/${REPO}/commit/${longSha}`, longSha],
      [`https://github.com/${REPO}/pull/123`, "#123"],
    ];
    for (const [href, text] of want) {
      const a = view().locator(`a[href="${href}"]`);
      if ((await a.count()) !== 1) throw new Error(`no link to ${href}: ${await view().innerHTML()}`);
      if ((await a.textContent()) !== text) throw new Error(`${href} reads ${await a.textContent()}`);
      if ((await a.getAttribute("target")) !== "_blank" || !(await a.getAttribute("rel"))?.includes("noopener")) {
        throw new Error(`${href} lacks target/rel`);
      }
    }
    // "abc" on the first Code: line is no commit; the id in code is still code.
    if ((await view().locator('a[href*="/commit/abc"]').count()) !== 0) throw new Error("a non-hash linked");
    if ((await view().locator(`a.md-card-link[data-card="${targetId}"]`).count()) !== 1) throw new Error("card link lost");
    // Every link the view holds is https, or the app's own card link.
    const hrefs = await view().locator("a").evaluateAll((as) => as.map((a) => a.getAttribute("href")));
    const bad = hrefs.filter((h) => !(h?.startsWith("https://") || h?.startsWith("/?b=")));
    if (bad.length) throw new Error(`unexpected hrefs: ${bad.join(", ")}`);
    await close();
  });

  await step("5 a card link to a missing or a deleted card opens the not-found drawer", async () => {
    await addIn("Todo", "doomed");
    const doomedId = await idOf("doomed");
    await open("doomed");
    await p.locator(".card-delete").click(); // the confirm is accepted
    await p.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
    await p.waitForFunction(
      () => ![...document.querySelectorAll(".card .title")].some((e) => e.textContent?.trim() === "doomed"),
      null,
      { timeout: TIMEOUT },
    );
    const missingId = "tk_00000000";
    await open("source");
    await p.locator(".detail-edit").click();
    await p.locator(".detail-description").fill(`Was ${doomedId}; never was ${missingId}.`);
    await p.locator(".detail-edit-done").click();
    await view().waitFor({ timeout: TIMEOUT });
    for (const id of [doomedId, missingId]) {
      await view().locator(`a.md-card-link[data-card="${id}"]`).click();
      await p.waitForSelector(".drawer .drawer-notfound", { timeout: TIMEOUT });
      if (new URL(p.url()).searchParams.get("card") !== id) throw new Error(`card= isn't ${id}: ${p.url()}`);
      await p.locator(".drawer-notfound button").click();
      await p.waitForSelector(".drawer", { state: "detached", timeout: TIMEOUT });
      await open("source");
      await view().waitFor({ timeout: TIMEOUT });
    }
    await close();
  });

  if (errors.length) throw new Error(`page errors: ${errors.join(" | ")}`);
  console.log("OK artifact-links");
} finally {
  await browser.close();
}
