import assert from "node:assert/strict";
import { launchBrowser, openBoard } from "./boards.mjs";
import { cardLinkSecrets } from "./card-link-security.mjs";

const base = `http://127.0.0.1:${process.env.PORT || 8390}/`;
const recoveryWarning = "Waiting for this board’s text recovery to finish…";
const hostWarning = "Connect to the board’s host to add cards";

const browser = await launchBrowser();
try {
  const owner = await browser.newContext();
  const host = await owner.newPage();
  await host.goto(base);
  await openBoard(host);
  const { ticket, topic } = await cardLinkSecrets(host);
  const invite = `${base}?b=board-a#${ticket}`;
  await owner.close(); // Board A cannot supply its columns for the rest of the test.

  const page = await (await browser.newContext()).newPage();
  await page.goto(base);
  await page.locator(".first-board input[name=board-name]").fill("Board B");
  await openBoard(page);
  await page.goto(invite);
  const banner = page.locator(".board-columns-syncing");
  await banner.waitFor();

  // Exercise the real mesh-to-UI notification without faulting the recovery journal.
  await page.evaluate((detail) => window.dispatchEvent(new CustomEvent("riftpipe:mesh-catch-up-held", { detail })), topic);
  assert.equal(await banner.textContent(), recoveryWarning);

  await page.selectOption(".board-select", "b:board-b");
  await page.waitForSelector(".add-card input");
  assert.equal(await banner.count(), 0);
  await page.selectOption(".board-select", "b:board-a");
  await banner.waitFor();
  try {
    await page.getByText(hostWarning, { exact: true }).waitFor({ timeout: 15_000 });
  } catch (error) {
    console.error(`Board A's banner after switching back: ${await banner.textContent()}`);
    throw error;
  }
  console.log("PASS: returning to a board whose host is offline clears its old recovery banner");
} finally {
  await browser.close();
}
