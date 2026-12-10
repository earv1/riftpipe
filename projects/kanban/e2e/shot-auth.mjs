// Capture screenshots of the auth bar in its four states for visual evidence.
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";
const PORT = process.env.PORT || "8140";
const base = `http://127.0.0.1:${PORT}/`;
const out = process.env.OUT || "/tmp";
const wait = (ms) => new Promise((r) => setTimeout(r, ms));

const browser = await chromium.launch({ headless: true });
const a = await (await browser.newContext({ viewport: { width: 1100, height: 720 } })).newPage();
await a.goto(base, { waitUntil: "load" });
await openBoard(a, { timeout: 20000 });
await a.waitForFunction(() => !!globalThis.riftpipe?.boardLink?.(), { timeout: 40000 });
const ticket = await a.evaluate(() => globalThis.riftpipe.boardLink());

const b = await (await browser.newContext({ viewport: { width: 1100, height: 720 } })).newPage();
await b.goto(base + "#" + ticket, { waitUntil: "load" });
await openBoard(b, { timeout: 20000 });
await wait(1500);

await a.locator(".auth-bar").screenshot({ path: `${out}/auth-unlocked.png` });
await a.locator(".lock-btn").click();
await wait(2500);
await a.locator(".auth-bar").screenshot({ path: `${out}/auth-owner-empty.png` });
await b.locator(".auth-bar").screenshot({ path: `${out}/auth-no-access.png` });
// B asks; the request lands in A's inbox.
await b.locator(".ask-btn").click();
await wait(2000);
await b.locator(".auth-bar").screenshot({ path: `${out}/auth-no-access-waiting.png` });
await a.locator(".req").first().waitFor({ timeout: 8000 });
await a.locator(".auth-bar").screenshot({ path: `${out}/auth-owner-inbox.png` });
await a.locator(".approve-btn").first().click();
await wait(2500);
await b.locator(".auth-bar").screenshot({ path: `${out}/auth-editor.png` });
console.log("wrote auth-unlocked/owner-empty/no-access/no-access-waiting/owner-inbox/editor.png to", out);
await browser.close();
