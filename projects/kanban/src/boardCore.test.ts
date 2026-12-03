import assert from "node:assert/strict";
import { createBoard } from "./boardCore.ts";
import { memFs } from "./memFs.ts";

const mk = (init = {}) => {
  const fs = memFs(init);
  const events: { kind: string; data: Record<string, unknown> }[] = [];
  const b = createBoard({ fs, boardId: () => "b1", logEvent: async (kind, data) => { events.push({ kind, data }); } });
  return { fs, events, b };
};

Deno.test("getBoard — seeds a fresh board with default columns", async () => {
  const { fs, b } = mk();
  const board = await b.getBoard();
  assert.equal(fs.files.get("board.md"), "# My Board\n\n- Todo\n- Doing\n- Done\n");
  assert.deepEqual(board.columns, ["Todo", "Doing", "Done"]);
});

Deno.test("addCard — writes card.md/row.toml, positions in order, logs card.create", async () => {
  const { fs, events, b } = mk();
  const card = await b.addCard("Todo", "x");
  assert.equal(fs.files.get(`tickets/${card.id}/card.md`), "# x\n");
  assert.equal(fs.files.get(`tickets/${card.id}/row.toml`), 'column = "Todo"\ndone = false\nposition = 0\n');
  assert.deepEqual(events, [{ kind: "card.create", data: { id: card.id, column: "Todo", title: "x" } }]);

  const second = await b.addCard("Todo", "y");
  assert.equal(second.position, 1);
});

Deno.test("patchCard — column change patches row.toml, keeps card.md, logs card.move", async () => {
  const { fs, events, b } = mk();
  const card = await b.addCard("Todo", "x");
  events.length = 0;
  await b.patchCard(card.id, { column: "Doing" });
  assert.equal(fs.files.get(`tickets/${card.id}/row.toml`), 'column = "Doing"\ndone = false\nposition = 0\n');
  assert.equal(fs.files.get(`tickets/${card.id}/card.md`), "# x\n");
  assert.deepEqual(events, [{ kind: "card.move", data: { id: card.id, from: "Todo", to: "Doing" } }]);
});

Deno.test("patchCard — title change rewrites card.md, settles one card.edit event", async () => {
  const { fs, events, b } = mk();
  const card = await b.addCard("Todo", "x");
  events.length = 0;
  await b.patchCard(card.id, { title: "y" });
  await b.flushPendingEdits();
  assert.equal(fs.files.get(`tickets/${card.id}/card.md`), "# y\n");
  assert.deepEqual(events, [{ kind: "card.edit", data: { id: card.id, field: "title", value: "y" } }]);
});

Deno.test("addComment — writes tickets/<id>/comments/<ts>__<author>.md, trimmed", async () => {
  const { fs, b } = mk();
  const card = await b.addCard("Todo", "x");
  const comment = await b.addComment(card.id, " hi ", "Agent 7");
  assert.equal(fs.files.get(`tickets/${card.id}/comments/${comment.id}.md`), "hi");
  assert.ok(comment.id.endsWith("__agent-7"));
});

Deno.test("deleteCard — removes card.md and row.toml", async () => {
  const { fs, b } = mk();
  const card = await b.addCard("Todo", "x");
  await b.deleteCard(card.id);
  const remaining = [...fs.files.keys()].filter((k) => k.startsWith(`tickets/${card.id}/`));
  assert.deepEqual(remaining, []);
});
