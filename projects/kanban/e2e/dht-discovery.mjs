// Board-record discovery (`?discovery=dht`), browser + CLI, with NO n0 DNS:
//   1. browser A hosts a board; CLI B joins A's share link with --discovery dht
//      and a local pkarr relay; A's card lands on B's disk;
//   2. B publishes itself into the sealed board record; A closes;
//   3. browser C opens A's (now dead) share link — it can only get A's card
//      from B, and only finds B through the board record.
// Fails if any page requests n0's DNS (dns.iroh.link).
import { chromium } from "playwright";
import { openBoard } from "./boards.mjs";
import { spawn } from "child_process";
import { readdirSync, existsSync, readFileSync } from "fs";
import { join } from "path";
import { setTimeout as sleep } from "timers/promises";

const PORT = process.env.PORT;
const NDIR = process.env.NDIR;
const BIN = process.env.BIN || "./target/debug/riftpipe";
const RELAY = process.env.RELAY; // the local pkarr relay's URL (run-dht-discovery.sh)
const TITLE = "from-a-via-dht";
const url = `http://127.0.0.1:${PORT}/?discovery=dht&pkarr=${encodeURIComponent(RELAY)}`; // no hash: A hosts

const bad = [];
const watchPage = (page, tag, lines) => {
  page.on("request", (r) => { if (r.url().includes("dns.iroh.link")) bad.push(`${tag}: ${r.url()}`); });
  page.on("console", (m) => {
    lines.push(m.text());
    if (m.type() === "error") console.log(`${tag} console:`, m.text());
  });
  page.on("pageerror", (e) => console.log(`${tag} pageerror:`, e.message));
};

async function waitFor(what, ms, ok) {
  for (let t = 0; t < ms; t += 200) {
    if (await ok()) return;
    await sleep(200);
  }
  throw new Error(`timed out: ${what}`);
}

const browser = await chromium.launch();
let cli = null;
let code = 1;
let cliErr = "";
try {
  const ctxA = await browser.newContext();
  const a = await ctxA.newPage();
  const aLines = [];
  watchPage(a, "A", aLines);
  await a.goto(url, { waitUntil: "load" });
  await openBoard(a, { timeout: 20000 });
  await a.waitForFunction(() => !!globalThis.riftpipe?.boardLink?.(), null, { timeout: 60000 });
  const href = await a.evaluate(() => globalThis.riftpipe.shareLink()); // the Share dialog's invite
  // The invite keeps how to find the board: C, opening it, looks it up the DHT way too.
  const inv = new URL(href);
  if (inv.searchParams.get("discovery") !== "dht" || inv.searchParams.get("pkarr") !== RELAY) {
    throw new Error(`the invite lost ?discovery=dht&pkarr=: ${href.slice(0, 120)}`);
  }
  console.log("share link:", href.slice(0, 90) + "...");

  console.log(`spawning: ${BIN} connect <href> ${NDIR} --discovery dht --pkarr-relay ${RELAY}`);
  cli = spawn(BIN, ["connect", href, NDIR, "--discovery", "dht", "--pkarr-relay", RELAY], {
    stdio: ["ignore", "pipe", "pipe"],
  });
  cli.stdout.on("data", (d) => process.stdout.write("[cli] " + d));
  cli.stderr.on("data", (d) => { cliErr += d; process.stdout.write("[cli!] " + d); });
  cli.on("exit", (c) => console.log("[cli] exited:", c));

  const input = a.locator(".add-card input").first();
  await input.fill(TITLE);
  await input.press("Enter");
  await a.waitForSelector(`text=${TITLE}`, { timeout: 10000 });

  await waitFor("A's card on the CLI peer's disk", 60000, () => {
    try {
      return readdirSync(join(NDIR, "tickets")).some((t) => {
        const p = join(NDIR, "tickets", t, "card.md");
        return existsSync(p) && readFileSync(p, "utf8").includes(TITLE);
      });
    } catch {
      return false;
    }
  });
  console.log("A → B OK: the card reached the CLI peer");

  await waitFor("B published the board record", 60000, () => cliErr.includes("[rendezvous] published board record"));
  console.log("B is in the board record");
  console.log("A's [rendezvous] lines:", aLines.filter((l) => l.includes("[rendezvous]") || l.includes("[discovery]")));

  await ctxA.close();
  await sleep(2000);
  console.log("A closed; opening its share link in a fresh browser C");

  const ctxC = await browser.newContext();
  const c = await ctxC.newPage();
  const cLines = [];
  watchPage(c, "C", cLines);
  await c.goto(href, { waitUntil: "load" });
  await c.waitForSelector(`text=${TITLE}`, { timeout: 90000 });
  console.log("C's [rendezvous] lines:", cLines.filter((l) => l.includes("[rendezvous]") || l.includes("[discovery]")));
  if (!cLines.some((l) => l.includes("[rendezvous] found"))) throw new Error("C never resolved the board record");
  if (bad.length) throw new Error(`requests to n0 DNS: ${bad.join(", ")}`);
  console.log("PASS: browser C found CLI B via the board record (A gone), no n0 DNS requests");
  code = 0;
} catch (e) {
  console.log("FAIL:", e.message);
} finally {
  if (cli) cli.kill();
  await browser.close();
}
process.exit(code);
