import assert from "node:assert/strict";
import { createBoard } from "./boardCore.ts";
import { memFs } from "./memFs.ts";
import { ReadOnlyBoardError, readOnlyFs } from "./readOnlyFs.ts";

Deno.test("readOnlyFs — reads board and cards, rejects writes with ReadOnlyBoardError, leaves memFs unchanged", async () => {
  const initial = {
    "board.md": "# B\n\n- Todo\n",
    "tickets/t1/card.md": "# Card One\n",
    "tickets/t1/row.toml": 'column = "Todo"\ndone = false\nposition = 0\n',
  };
  const m = memFs(initial);
  const ro = readOnlyFs(m, "b");
  const board = createBoard({
    fs: ro,
    fsOf: () => ro,
    logEvent: async () => {
      throw new Error("no");
    },
    boardId: () => "x",
  });

  const got = await board.getBoard("b");
  assert.equal(got.title, "B");
  assert.deepEqual(got.columns, ["Todo"]);
  assert.equal(got.cards.length, 1);
  assert.equal(got.cards[0].id, "t1");
  assert.equal(got.cards[0].title, "Card One");
  assert.equal(got.cards[0].column, "Todo");

  await assert.rejects(
    () => board.addCard("b", "Todo", "New"),
    (err: unknown) =>
      err instanceof ReadOnlyBoardError &&
      err.name === "ReadOnlyBoardError" &&
      err.message === "board “b” isn't open here — open it to change it",
  );

  assert.equal(m.files.size, 3);
  assert.equal(m.deleted.size, 0);
  assert.equal(m.files.get("board.md"), initial["board.md"]);
  assert.equal(m.files.get("tickets/t1/card.md"), initial["tickets/t1/card.md"]);
  assert.equal(m.files.get("tickets/t1/row.toml"), initial["tickets/t1/row.toml"]);
});

Deno.test("readOnlyFs — readBytes, list, isFile, isDeleted and direct write/writeBytes/remove", async () => {
  const m = memFs({ "a/b.txt": "hi" });
  const ro = readOnlyFs(m, "other");

  assert.equal(await ro.isFile("a/b.txt"), true);
  assert.equal(await ro.isFile("a/missing.txt"), false);
  assert.equal(await ro.isDeleted("a/b.txt"), false);
  assert.deepEqual(await ro.list("a"), ["b.txt"]);
  assert.deepEqual(await ro.readBytes("a/b.txt"), new TextEncoder().encode("hi"));

  await assert.rejects(() => ro.write("a/b.txt", "x"), ReadOnlyBoardError);
  await assert.rejects(() => ro.writeBytes("a/b.txt", new Uint8Array([1])), ReadOnlyBoardError);
  await assert.rejects(() => ro.remove("a/b.txt"), ReadOnlyBoardError);
  assert.equal(m.files.get("a/b.txt"), "hi");
  assert.equal(m.deleted.size, 0);
});
