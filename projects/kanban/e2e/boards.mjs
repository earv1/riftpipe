// Shared e2e helpers: one board per tree. A browser with no board yet shows the first-board form;
// a test names its first board "My Board" (slug "my-board") before it touches cards.

/** The local slug of the board every single-board e2e works in (named "My Board"). */
export const BOARD = "my-board";

/** A path inside the live board's OPFS tree: the board is the tree root, so no slug prefix. */
export const boardPath = (...parts) => parts.join("/");

/** Wait until `page` shows a board's columns. On a browser with no board yet (the first-board
 *  form, `.first-board`), submit it with its default name "My Board" first. A page opened on a
 *  board link joins that board and never shows the form. */
export async function openBoard(page, { timeout = 20000 } = {}) {
  await page.waitForSelector(".add-card input, .first-board", { timeout });
  if (!(await page.locator(".add-card input").count()) && (await page.locator(".first-board").count())) {
    await page.locator(".first-board button[type=submit]").click();
  }
  await page.waitForSelector(".add-card input", { timeout });
}
