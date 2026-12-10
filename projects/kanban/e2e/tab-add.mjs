// Two tabs of one browser profile (shared OPFS + identity): how long a card added in either tab
// takes to show in that tab and in its sibling (tk_4d7772ed). A1 opens the board and seeds
// SEED cards; then A2 opens and the two tabs add ADDS cards each, alternating, A2 first right
// after it opens (as iroh-mesh-n's phase 4 does). Meanwhile A1 rewrites a seed card's
// description CHURN_MS ms after each write lands (0 = off): the stream of changes a peer typing
// into a card sends (its live save fires per keystroke), reaching both tabs. Each add prints an
// ADD line with where its time went (addTiming.mjs). Fails if any card isn't shown within
// TIMEOUT_MS by both tabs.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";
import { pageNow, phaseSummary, tracePerf } from "./addTiming.mjs";

const PORT = process.env.PORT || "8133";
const SEED = parseInt(process.env.SEED || "12", 10);
const ADDS = parseInt(process.env.ADDS || "3", 10);
const CHURN_MS = parseInt(process.env.CHURN_MS ?? "250", 10);
const TIMEOUT_MS = 60000;
const base = `http://127.0.0.1:${PORT}/`;
const rnd = () => Math.random().toString(16).slice(2, 7);

const ownMs = { A1: [], A2: [] };
const siblingMs = [];

/** Add `title` on `pg` (tab `name`); wait for it there, then on `sibling`. */
async function add(name, pg, sibling, title) {
  const since = await pageNow(pg);
  const t0 = Date.now();
  const inp = pg.locator(".add-card input").first();
  await inp.fill(title);
  await inp.press("Enter");
  try {
    await pg.waitForSelector(`text=${title}`, { timeout: TIMEOUT_MS });
  } catch (e) {
    console.log(`ADD ${name} not shown in ${TIMEOUT_MS} ms: ${await phaseSummary(pg, since)}`);
    throw e;
  }
  const own = Date.now() - t0;
  ownMs[name].push(own);
  console.log(`ADD ${name} ${own} ms: ${await phaseSummary(pg, since)}`);
  await sibling.waitForSelector(`text=${title}`, { timeout: TIMEOUT_MS });
  siblingMs.push(Date.now() - t0);
}

const browser = await chromium.launch();
let code = 1;
try {
  const ctx = await browser.newContext();
  await tracePerf(ctx);
  const a1 = await ctx.newPage();
  a1.on("pageerror", (e) => console.log("A1 pageerror:", e.message));
  await a1.goto(base, { waitUntil: "load" });
  await openBoard(a1, { timeout: 30000 });
  for (let i = 0; i < SEED; i++) {
    const inp = a1.locator(".add-card input").first();
    const t = `seed-${i}-${rnd()}`;
    await inp.fill(t);
    await inp.press("Enter");
    await a1.waitForSelector(`text=${t}`, { timeout: TIMEOUT_MS });
  }
  console.log(`A1 seeded ${SEED} cards`);

  const a2 = await ctx.newPage();
  a2.on("pageerror", (e) => console.log("A2 pageerror:", e.message));
  await a2.goto(base, { waitUntil: "load" });
  await openBoard(a2, { timeout: 30000 });
  if (CHURN_MS > 0) {
    await a1.evaluate((ms) => {
      void (async () => {
        const id = (await globalThis.riftpipe.listDir("tickets")).find((n) => !n.startsWith("."));
        const path = `tickets/${id}/card.md`;
        const head = ((await globalThis.riftpipe.readFile(path)) ?? "").split("\n")[0];
        for (let n = 0; ; n++) {
          await globalThis.riftpipe.writeFile(path, `${head}\n\ntyping ${n}\n`);
          await new Promise((r) => setTimeout(r, ms));
        }
      })();
    }, CHURN_MS);
    console.log(`A1 rewrites a seed card every ${CHURN_MS} ms`);
  }
  for (let i = 0; i < ADDS; i++) {
    await add("A2", a2, a1, `A2-${i}-${rnd()}`);
    await add("A1", a1, a2, `A1-${i}-${rnd()}`);
  }
  console.log(`own-add ms A2 ${JSON.stringify(ownMs.A2)} A1 ${JSON.stringify(ownMs.A1)} · sibling saw it (ms from the add) ${JSON.stringify(siblingMs)}`);
  console.log("PASS: every add showed in both tabs");
  code = 0;
} catch (e) {
  console.log(`own-add ms A2 ${JSON.stringify(ownMs.A2)} A1 ${JSON.stringify(ownMs.A1)}`);
  console.log("FAIL:", e.message);
} finally {
  await browser.close();
}
process.exit(code);
