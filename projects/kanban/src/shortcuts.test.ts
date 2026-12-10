import assert from "node:assert/strict";
import { findPos, isDir, isTypingTarget, neighbourColumn, newCardColumn, SHORTCUTS, shortcutFor, stepFocus } from "./shortcuts.ts";

const k = (key: string, mods = {}) => ({ key, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false, ...mods });

Deno.test("shortcutFor — the keys, and none with modifiers", () => {
  assert.equal(shortcutFor(k("n")), "new");
  assert.equal(shortcutFor(k("?", { shiftKey: true })), "help");
  assert.equal(shortcutFor(k("[")), "move-left");
  assert.equal(shortcutFor(k("]")), "move-right");
  assert.equal(shortcutFor(k("ArrowUp")), "up");
  assert.equal(shortcutFor(k("ArrowDown")), "down");
  assert.equal(shortcutFor(k("ArrowLeft")), "left");
  assert.equal(shortcutFor(k("ArrowRight")), "right");
  assert.equal(shortcutFor(k("N")), null);
  assert.equal(shortcutFor(k("x")), null);
  assert.equal(shortcutFor(k("Enter")), null);
  assert.equal(shortcutFor(k("/")), null);
  assert.equal(shortcutFor(k("n", { ctrlKey: true })), null);
  assert.equal(shortcutFor(k("n", { metaKey: true })), null);
  assert.equal(shortcutFor(k("n", { altKey: true })), null);
  assert.equal(shortcutFor(k("ArrowDown", { shiftKey: true })), null);
  assert.equal(shortcutFor(k("?", { metaKey: true })), null);
});

Deno.test("isDir — the arrows' moves only", () => {
  for (const d of ["left", "right", "up", "down"] as const) assert.equal(isDir(d), true);
  for (const a of ["new", "help", "move-left", "move-right"] as const) assert.equal(isDir(a), false);
});

Deno.test("isTypingTarget — fields and editable content, not buttons or nothing", () => {
  assert.equal(isTypingTarget(null), false);
  assert.equal(isTypingTarget(undefined), false);
  assert.equal(isTypingTarget({ isContentEditable: true }), true);
  assert.equal(isTypingTarget({ isContentEditable: false, closest: (s: string) => (s.includes("input") ? {} : null) }), true);
  assert.equal(isTypingTarget({ isContentEditable: false, closest: () => null }), false);
  assert.equal(isTypingTarget({}), false);
});

Deno.test("newCardColumn", () => {
  assert.equal(newCardColumn(["Backlog", "TODO", "Done"]), "TODO");
  assert.equal(newCardColumn(["Done", "Next", "Later"]), "Next");
  assert.equal(newCardColumn(["Done"]), null);
  assert.equal(newCardColumn([]), null);
  // Only Doing shown on a board whose Done column is Shipped: Doing still takes the card.
  assert.equal(newCardColumn(["Backlog", "Doing", "Shipped"], ["Doing"]), "Doing");
  assert.equal(newCardColumn(["Backlog", "Doing", "Shipped"], ["Doing", "Shipped"]), "Doing");
  assert.equal(newCardColumn(["Backlog", "Doing", "Shipped"], ["Shipped"]), null);
});

Deno.test("neighbourColumn", () => {
  const cols = ["A", "B", "C"];
  assert.equal(neighbourColumn(cols, "B", -1), "A");
  assert.equal(neighbourColumn(cols, "B", 1), "C");
  assert.equal(neighbourColumn(cols, "A", -1), null);
  assert.equal(neighbourColumn(cols, "C", 1), null);
  assert.equal(neighbourColumn(cols, "Z", 1), null);
});

Deno.test("findPos and stepFocus", () => {
  const grid = [["a", "b", "c"], [], ["d"]];
  assert.deepEqual(findPos(grid, "d"), { col: 2, row: 0 });
  assert.equal(findPos(grid, "z"), null);
  assert.deepEqual(stepFocus(grid, null, "left"), { col: 0, row: 0 });
  assert.deepEqual(stepFocus(grid, { col: 0, row: 0 }, "down"), { col: 0, row: 1 });
  assert.deepEqual(stepFocus(grid, { col: 0, row: 2 }, "down"), { col: 0, row: 2 });
  assert.deepEqual(stepFocus(grid, { col: 0, row: 0 }, "up"), { col: 0, row: 0 });
  assert.deepEqual(stepFocus(grid, { col: 0, row: 2 }, "right"), { col: 2, row: 0 });
  assert.deepEqual(stepFocus(grid, { col: 2, row: 0 }, "left"), { col: 0, row: 0 });
  assert.deepEqual(stepFocus(grid, { col: 2, row: 0 }, "right"), { col: 2, row: 0 });
  assert.equal(stepFocus([[], []], null, "down"), null);
});

Deno.test("SHORTCUTS lists every key the handler takes", () => {
  const keys = SHORTCUTS.flatMap((s) => s.keys);
  for (const key of ["n", "/", "[", "]", "?", "Enter", "Esc"]) assert.ok(keys.includes(key), key);
});
