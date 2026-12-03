// Shared e2e helpers for multi-board: a tree has no board until a project is created, so a
// test opens (or creates) the project "my-board" before it touches cards.

/** The project every single-board e2e works in (dir `my-board/`, title "My Board"). */
export const BOARD = "my-board";

/** Wait until `page` shows a board's columns. On a tree with no project yet (the
 *  first-project form, `.first-project`), create "My Board" first — if a peer's copy syncs in
 *  meanwhile, the form opens that one, so this is safe on every peer. */
export async function openBoard(page, { timeout = 20000 } = {}) {
  await page.waitForSelector(".add-card input, .first-project", { timeout });
  if (!(await page.locator(".add-card input").count()) && (await page.locator(".first-project").count())) {
    await page.locator(".first-project button[type=submit]").click();
  }
  await page.waitForSelector(".add-card input", { timeout });
}
