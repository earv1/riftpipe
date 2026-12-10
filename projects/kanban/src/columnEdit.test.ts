import assert from "node:assert/strict";
import { parseBoardMd } from "./boardFormat.ts";
import {
  addColumnTo,
  checkDoneKept,
  cleanColumnName,
  MAX_COLUMN_NAME,
  moveColumnIn,
  placeLostCards,
  removeColumnFrom,
  renameColumnIn,
  replaceBoardColumns,
} from "./columnEdit.ts";

Deno.test("cleanColumnName — trimmed, inner whitespace collapsed; empty or too long throws", () => {
  assert.equal(cleanColumnName("  In \n progress "), "In progress");
  assert.throws(() => cleanColumnName("   "), /a column needs a name/);
  assert.equal(cleanColumnName("x".repeat(MAX_COLUMN_NAME)).length, MAX_COLUMN_NAME);
  assert.throws(() => cleanColumnName("x".repeat(MAX_COLUMN_NAME + 1)), /at most 40 characters/);
});

Deno.test("addColumnTo — before the Done column, so it stays Done; a name taken in any case throws", () => {
  assert.deepEqual(addColumnTo(["Todo", "Doing", "Done"], "Review"), ["Todo", "Doing", "Review", "Done"]);
  // No column named Done: the last one is the Done column, and the new one goes before it.
  assert.deepEqual(addColumnTo(["Backlog", "Shipped"], "Now"), ["Backlog", "Now", "Shipped"]);
  assert.deepEqual(addColumnTo(["Todo", "Done", "Later"], "Doing"), ["Todo", "Doing", "Done", "Later"]);
  assert.deepEqual(addColumnTo([], "Todo"), ["Todo"]);
  assert.throws(() => addColumnTo(["Todo", "Done"], "todo"), /there is already a column “Todo”/);
});

Deno.test("renameColumnIn — in place; a case change is fine; an unknown column or a taken name throws", () => {
  assert.deepEqual(renameColumnIn(["Todo", "Doing", "Done"], "Doing", "In progress"), ["Todo", "In progress", "Done"]);
  assert.deepEqual(renameColumnIn(["todo", "Done"], "todo", "Todo"), ["Todo", "Done"]);
  assert.throws(() => renameColumnIn(["Todo", "Done"], "Nope", "X"), /no column “Nope”/);
  assert.throws(() => renameColumnIn(["Todo", "Doing", "Done"], "Doing", "DONE"), /there is already a column “Done”/);
});

Deno.test("moveColumnIn — to an index of the result, clamped; an unknown column throws", () => {
  const cols = ["A", "B", "C", "D"];
  assert.deepEqual(moveColumnIn(cols, "A", 2), ["B", "C", "A", "D"]);
  assert.deepEqual(moveColumnIn(cols, "D", 1), ["A", "D", "B", "C"]);
  assert.deepEqual(moveColumnIn(cols, "B", -5), ["B", "A", "C", "D"]);
  assert.deepEqual(moveColumnIn(cols, "B", 99), ["A", "C", "D", "B"]);
  assert.deepEqual(cols, ["A", "B", "C", "D"]);
  assert.throws(() => moveColumnIn(cols, "E", 0), /no column “E”/);
});

Deno.test("removeColumnFrom — drops it; an unknown column or the last one throws", () => {
  assert.deepEqual(removeColumnFrom(["Todo", "Review", "Done"], "Review"), ["Todo", "Done"]);
  assert.throws(() => removeColumnFrom(["Todo", "Done"], "Nope"), /no column “Nope”/);
  assert.throws(() => removeColumnFrom(["Todo"], "Todo"), /a board needs at least one column/);
});

Deno.test("replaceBoardColumns — the column lines replaced where they were; every other line kept", () => {
  const md = "# riftpipe\n\nrepo: earv1/riftpipe\n\n- Todo\n- Doing\n- Done\n\nnotes stay\n";
  assert.equal(
    replaceBoardColumns(md, ["Todo", "Review", "Done"]),
    "# riftpipe\n\nrepo: earv1/riftpipe\n\n- Todo\n- Review\n- Done\n\nnotes stay\n",
  );
  // Column lines split by other lines come together where the first one was.
  assert.equal(replaceBoardColumns("# B\n- A\nrepo: o/r\n- C\n", ["C", "A"]), "# B\n- C\n- A\nrepo: o/r\n");
  // No column lines: appended after a blank line.
  assert.equal(replaceBoardColumns("# B\n", ["Todo"]), "# B\n\n- Todo\n");
  assert.equal(replaceBoardColumns("", ["Todo"]), "- Todo\n");
  // CRLF files get CRLF on the new lines, also at the end without a final line end.
  assert.equal(replaceBoardColumns("# B\r\n\r\n- A\r\n- B\r\n", ["B", "A", "C"]), "# B\r\n\r\n- B\r\n- A\r\n- C\r\n");
  assert.equal(replaceBoardColumns("# B\r\n- A", ["A", "C"]), "# B\r\n- A\r\n- C");
  assert.equal(replaceBoardColumns("# B\r\n", ["Todo"]), "# B\r\n\r\n- Todo\r\n");
  // What it writes reads back as those columns.
  assert.deepEqual(parseBoardMd(replaceBoardColumns(md, ["X", "Y"])).columns, ["X", "Y"]);
});

Deno.test("checkDoneKept — an edit that changes which column is Done throws; a rename of Done itself is fine", () => {
  const done = /would make “(.+)” the Done column instead of “(.+)”/;
  // Removing Done leaves Doing last: it would become the Done column.
  assert.throws(() => checkDoneKept(["Todo", "Doing", "Done"], ["Todo", "Doing"]), /would make “Doing” the Done column instead of “Done”/);
  // Renaming Done on a board with a column after it: Later, the last, would take over.
  assert.throws(() => checkDoneKept(["Todo", "Done", "Later"], ["Todo", "Finished", "Later"], { from: "Done", to: "Finished" }), done);
  // No column named Done: the last is Done, so moving it, or another column behind it, changes it.
  assert.throws(() => checkDoneKept(["Backlog", "Shipped"], ["Shipped", "Backlog"]), /would make “Backlog” the Done column instead of “Shipped”/);
  assert.throws(() => checkDoneKept(["Backlog", "Now", "Shipped"], ["Backlog", "Shipped", "Now"]), done);
  // A column named Done added (or renamed into) on such a board takes over.
  assert.throws(() => checkDoneKept(["Backlog", "Shipped"], ["Backlog", "Done", "Shipped"]), /would make “Done” the Done column instead of “Shipped”/);
  assert.throws(() => checkDoneKept(["Backlog", "Now", "Shipped"], ["Backlog", "Done", "Shipped"], { from: "Now", to: "Done" }), done);
  // Kept: Done renamed (as the last, or in another case), a named Done moved, a column added or removed elsewhere.
  checkDoneKept(["Todo", "Done"], ["Todo", "Finished"], { from: "Done", to: "Finished" });
  checkDoneKept(["Todo", "Done", "Later"], ["Todo", "done", "Later"], { from: "Done", to: "done" });
  checkDoneKept(["Todo", "Doing", "Done"], ["Done", "Todo", "Doing"]);
  checkDoneKept(["Todo", "Done"], ["Todo", "Review", "Done"]);
  checkDoneKept(["Todo", "Review", "Done"], ["Todo", "Done"]);
  checkDoneKept([], ["Todo"]);
});

Deno.test("placeLostCards — a card in a column the board lacks shows in the first one, naming its own", () => {
  const cards = [{ id: "a", column: "Doing" }, { id: "b", column: "Todo" }];
  assert.deepEqual(placeLostCards(cards, ["Todo", "In progress", "Done"]), [
    { id: "a", column: "Todo", lostColumn: "Doing" },
    { id: "b", column: "Todo" },
  ]);
  // Every column known, or no columns at all: unchanged.
  assert.deepEqual(placeLostCards(cards, ["Todo", "Doing"]), cards);
  assert.deepEqual(placeLostCards(cards, []), cards);
  assert.deepEqual(cards[0], { id: "a", column: "Doing" });
});
