import assert from "node:assert/strict";
import { columnForDone, createBoard } from "./boardCore.ts";
import { doneColumn, isDoneColumn } from "./boardFormat.ts";
import { subdirFs } from "./boardFs.ts";
import { isValidProjectSlug } from "./projects.ts";
import { memFs } from "./memFs.ts";

const fsOf = (fs: ReturnType<typeof memFs>) => (p: string) => {
  if (!isValidProjectSlug(p)) throw new Error(`invalid project “${p}”`);
  return subdirFs(fs, p);
};

const mk = (init = {}) => {
  const fs = memFs(init);
  const events: { kind: string; data: Record<string, unknown>; project: string }[] = [];
  const b = createBoard({ fsOf: fsOf(fs), boardId: () => "b1", logEvent: async (kind, data, project) => { events.push({ kind, data, project }); } });
  return { fs, events, b };
};

Deno.test("getBoard — a project with no board.md yet is the default board, titled by its slug, nothing written", async () => {
  const { fs, b } = mk();
  const board = await b.getBoard("alpha");
  assert.equal(board.title, "alpha");
  assert.deepEqual(board.columns, ["Todo", "Doing", "Done"]);
  assert.equal(fs.files.size, 0);
});

Deno.test("getBoard — the repo board.md names (null without one); a rename keeps the repo line", async () => {
  const { fs, b } = mk({ "alpha/board.md": "# Alpha\n\nrepo: earv1/riftpipe\n\n- Todo\n" });
  assert.equal((await b.getBoard("alpha")).repo, "earv1/riftpipe");
  await b.renameBoard("alpha", "Alpha 2");
  assert.equal(fs.files.get("alpha/board.md"), "# Alpha 2\n\nrepo: earv1/riftpipe\n\n- Todo\n");
  assert.equal((await b.getBoard("beta")).repo, null);
});

Deno.test("getAllBoards — every project, loaded, with its project set", async () => {
  const { b } = mk();
  await b.initBoard("alpha", "Alpha App");
  await b.initBoard("beta", "beta", ["Backlog", " Now "]);
  const boards = await b.getAllBoards([{ slug: "alpha", title: "Alpha App" }, { slug: "beta", title: "beta" }]);
  assert.deepEqual(boards.map((x) => x.project), ["alpha", "beta"]);
});

Deno.test("addCard — writes card.md/row.toml, positions in order, logs card.create with the project (not in the data)", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  events.length = 0;
  const card = await b.addCard("alpha", "Todo", "x");
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# x\n");
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/row.toml`), 'column = "Todo"\ndone = false\nposition = 0\n');
  assert.deepEqual(events, [{ kind: "card.create", data: { id: card.id, column: "Todo", title: "x" }, project: "alpha" }]);

  const second = await b.addCard("alpha", "Todo", "y");
  assert.equal(second.position, 1);
});

Deno.test("addCard — an id the board has (a card, or a deleted card's tombstone) is drawn again", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  await fs.write("alpha/tickets/tk_00000001/card.md", "# taken\n");
  await fs.write("alpha/tickets/tk_00000002/card.md", "# deleted\n");
  await fs.remove("alpha/tickets/tk_00000002/card.md");
  const draws = [1, 2, 1, 3].map((n) => (n + 0.5) / 4_294_967_296);
  const random = Math.random;
  Math.random = () => draws.shift() ?? random();
  try {
    const card = await b.addCard("alpha", "Todo", "fresh");
    assert.equal(card.id, "tk_00000003");
    assert.equal(draws.length, 0);
  } finally {
    Math.random = random;
  }
  assert.equal(fs.files.get("alpha/tickets/tk_00000001/card.md"), "# taken\n");
});

Deno.test("addCard — tags: cleaned, as row fields, in the returned Card", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "t", { tags: ["Bug", "ungroomed"] });
  assert.equal(
    fs.files.get(`alpha/tickets/${card.id}/row.toml`),
    'column = "Todo"\ndone = false\nposition = 0\ntag-bug = true\ntag-ungroomed = true\n',
  );
  assert.deepEqual((await b.getBoard("alpha")).cards[0].tags, ["bug", "ungroomed"]);
});

Deno.test("setTags — adds/removes row fields and a card.tag event; no-op change logs nothing; rejects a missing card", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "t", { tags: ["Bug", "ungroomed"] });
  events.length = 0;
  const after = await b.setTags("alpha", card.id, ["p1"], ["ungroomed"]);
  assert.deepEqual(after.tags, ["bug", "p1"]);
  const row = fs.files.get(`alpha/tickets/${card.id}/row.toml`) as string;
  assert.ok(row.includes("tag-p1 = true"));
  assert.ok(!row.includes("tag-ungroomed"));
  assert.ok(row.includes('column = "Todo"'));
  assert.deepEqual(events, [{ kind: "card.tag", data: { id: card.id, added: ["p1"], removed: ["ungroomed"] }, project: "alpha" }]);

  events.length = 0;
  await b.setTags("alpha", card.id, [], []);
  assert.deepEqual(events, []);

  await b.patchCard("alpha", card.id, { column: "Doing" });
  assert.ok((fs.files.get(`alpha/tickets/${card.id}/row.toml`) as string).includes("tag-p1 = true"));

  await assert.rejects(() => b.setTags("alpha", "tk_missing", ["a"], []), /no card/);
});

Deno.test("moveCard — rejects an unknown column; moves a card to the bottom of a column", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  await b.addCard("alpha", "Doing", "existing");
  const card = await b.addCard("alpha", "Todo", "x");
  await assert.rejects(() => b.moveCard("alpha", card.id, "Nope"), /no column/);
  const moved = await b.moveCard("alpha", card.id, "Doing");
  assert.equal(moved.column, "Doing");
  assert.equal(moved.position, 1);
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/row.toml`), 'column = "Doing"\ndone = false\nposition = 1\n');
});

Deno.test("patchCard — column change patches row.toml, keeps card.md, logs card.move", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  events.length = 0;
  await b.patchCard("alpha", card.id, { column: "Doing" });
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/row.toml`), 'column = "Doing"\ndone = false\nposition = 0\n');
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# x\n");
  assert.deepEqual(events, [{ kind: "card.move", data: { id: card.id, from: "Todo", to: "Doing" }, project: "alpha" }]);
});

Deno.test("patchCard — title change rewrites card.md, settles one card.edit event", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  events.length = 0;
  await b.patchCard("alpha", card.id, { title: "y" });
  await b.flushPendingEdits();
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# y\n");
  assert.deepEqual(events, [{ kind: "card.edit", data: { id: card.id, field: "title", value: "y" }, project: "alpha" }]);
});

Deno.test("addComment — writes <project>/tickets/<id>/comments/<ts>__<author>.md, trimmed", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  const comment = await b.addComment("alpha", card.id, " hi ", "Agent 7");
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/comments/${comment.id}.md`), "hi");
  assert.ok(comment.id.endsWith("__agent-7"));
});

Deno.test("deleteCard — removes card.md and row.toml", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  await b.deleteCard("alpha", card.id);
  const remaining = [...fs.files.keys()].filter((k) => k.startsWith(`alpha/tickets/${card.id}/`));
  assert.deepEqual(remaining, []);
});

Deno.test("editCard — one row patch and one card.md write for done (a move to Done), tags, title and an appended description", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const other = await b.addCard("alpha", "Done", "other");
  const card = await b.addCard("alpha", "Todo", "a", { tags: ["ungroomed"], description: "Old." });
  const writes: string[] = [];
  const write = fs.write;
  fs.write = async (p, c) => { writes.push(p); await write(p, c); };
  events.length = 0;
  const out = await b.editCard("alpha", card.id, {
    title: "A",
    description: (d) => d + "\n\nMore.",
    done: true,
    addTags: ["p1"],
    removeTags: ["ungroomed"],
  });
  assert.deepEqual(writes, [`alpha/tickets/${card.id}/row.toml`, `alpha/tickets/${card.id}/card.md`]);
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# A\n\nOld.\n\nMore.\n");
  assert.deepEqual({ column: out.column, position: out.position, done: out.done, tags: out.tags }, {
    column: "Done", position: other.position + 1, done: true, tags: ["p1"],
  });
  assert.match(fs.files.get(`alpha/tickets/${card.id}/row.toml`) as string, /column = "Done"\ndone = true\n/);
  assert.deepEqual(events.map((e) => e.kind), ["card.move", "card.tag"]);
  await b.flushPendingEdits();
  assert.deepEqual(events.slice(2).map((e) => e.data.field), ["title", "description"]);
});

Deno.test("editCard — an unknown column or a bad tag throws with nothing written", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "a");
  const before = new Map(fs.files);
  await assert.rejects(() => b.editCard("alpha", card.id, { title: "X", column: "Nope" }), /no column/);
  await assert.rejects(() => b.editCard("alpha", card.id, { title: "X", column: "Doing", addTags: ["!!"] }), /invalid tag/);
  await assert.rejects(() => b.editCard("alpha", "tk_00000000", { title: "X" }), /no card/);
  assert.deepEqual(fs.files, before);
});

Deno.test("addCard — a column the board lacks throws, nothing written", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha", ["Todo", "Done"]);
  const before = new Map(fs.files);
  await assert.rejects(() => b.addCard("alpha", "Doing", "x"), /no column “Doing” on alpha/);
  assert.deepEqual(fs.files, before);
  assert.equal((await b.addCard("alpha", "", "first column")).column, "Todo");
});

Deno.test("boardName — reads riftpipe-board.toml, falls back to board.md heading, else null", async () => {
  const { fs, b } = mk({
    "alpha/riftpipe-board.toml": 'name = "Toml Name"\n',
    "alpha/board.md": "# Md Name\n\n- Todo\n",
    "beta/board.md": "# Only Md\n\n- Todo\n",
  });
  assert.equal(await b.boardName("alpha"), "Toml Name");
  assert.equal(await b.boardName("beta"), "Only Md");
  assert.equal(await b.boardName("gamma"), null);
  // Blank name in toml falls back to board.md
  await fs.write("alpha/riftpipe-board.toml", 'name = ""\n');
  assert.equal(await b.boardName("alpha"), "Md Name");
});

Deno.test("backfillBoardName — writes toml from board.md, never overwrites and never resurrects a deleted toml", async () => {
  const { fs, b } = mk({
    "alpha/board.md": "# Alpha   Board\n\n- Todo\n",
    "beta/board.md": "# Beta\n\n- Todo\n",
    "beta/riftpipe-board.toml": 'name = "Existing"\n',
  });
  assert.equal(await b.backfillBoardName("alpha"), true);
  assert.equal(fs.files.get("alpha/riftpipe-board.toml"), 'name = "Alpha Board"\n');

  // Does not overwrite existing toml
  assert.equal(await b.backfillBoardName("beta"), false);
  assert.equal(fs.files.get("beta/riftpipe-board.toml"), 'name = "Existing"\n');

  // Does not resurrect a deleted toml
  await fs.remove("alpha/riftpipe-board.toml");
  assert.equal(await b.backfillBoardName("alpha"), false);
  assert.equal(fs.files.get("alpha/riftpipe-board.toml"), undefined);

  // No board.md -> false
  assert.equal(await b.backfillBoardName("gamma"), false);
});

Deno.test("renameBoard — writes both files and logs board.rename", async () => {
  const { fs, events, b } = mk({
    "alpha/board.md": "# Old Title\n\n- Backlog\n- Done\n",
  });
  const name = await b.renameBoard("alpha", "  New   Title ");
  assert.equal(name, "New Title");
  assert.equal(fs.files.get("alpha/riftpipe-board.toml"), 'name = "New Title"\n');
  assert.equal(fs.files.get("alpha/board.md"), "# New Title\n\n- Backlog\n- Done\n");
  assert.deepEqual(events, [{ kind: "board.rename", data: { name: "New Title" }, project: "alpha" }]);

  // Works when board.md does not exist
  events.length = 0;
  await b.renameBoard("beta", "Beta");
  assert.equal(fs.files.get("beta/riftpipe-board.toml"), 'name = "Beta"\n');
  assert.equal(fs.files.get("beta/board.md"), undefined);
  assert.deepEqual(events, [{ kind: "board.rename", data: { name: "Beta" }, project: "beta" }]);
});

Deno.test("initBoard — writes toml and board.md, keeps an existing board.md, logs board.create", async () => {
  const { fs, events, b } = mk({
    "beta/board.md": "# Keep Me\n\n- Custom\n",
  });
  const n1 = await b.initBoard("alpha", "Alpha", ["Todo", "Done"]);
  assert.equal(n1, "Alpha");
  assert.equal(fs.files.get("alpha/riftpipe-board.toml"), 'name = "Alpha"\n');
  assert.equal(fs.files.get("alpha/board.md"), "# Alpha\n\n- Todo\n- Done\n");
  assert.deepEqual(events[0], { kind: "board.create", data: { name: "Alpha", columns: ["Todo", "Done"] }, project: "alpha" });

  events.length = 0;
  const n2 = await b.initBoard("beta", "Beta");
  assert.equal(n2, "Beta");
  assert.equal(fs.files.get("beta/riftpipe-board.toml"), 'name = "Beta"\n');
  assert.equal(fs.files.get("beta/board.md"), "# Keep Me\n\n- Custom\n");
  assert.deepEqual(events[0], { kind: "board.create", data: { name: "Beta", columns: ["Todo", "Doing", "Done"] }, project: "beta" });
});

Deno.test("ticketsOf — uses current deps.fsOf(project) when it switches between read-only and writable", async () => {
  const backing = memFs({ "alpha/board.md": "# Alpha\n\n- Todo\n" });
  const roErr = () => new Error("ReadOnlyBoardError");
  const rwFs = subdirFs(backing, "alpha");
  const roFs = {
    ...rwFs,
    write: async () => { throw roErr(); },
    writeBytes: async () => { throw roErr(); },
    remove: async () => { throw roErr(); },
  };

  let writable = false;
  const b = createBoard({
    fsOf: () => (writable ? rwFs : roFs),
    boardId: () => "b1",
    logEvent: async () => {},
  });

  // Read first while read-only, then try to write -> refused
  await b.getBoard("alpha");
  await assert.rejects(() => b.addCard("alpha", "Todo", "One"), /ReadOnlyBoardError/);

  // Switch fsOf to writable -> writes succeed on backing
  writable = true;
  const card = await b.addCard("alpha", "Todo", "One");
  assert.equal(card.title, "One");
  assert.ok(backing.files.has(`alpha/tickets/${card.id}/row.toml`));

  // Switch back to read-only -> writes refused again
  writable = false;
  await assert.rejects(() => b.patchCard("alpha", card.id, { title: "Two" }), /ReadOnlyBoardError/);
  await assert.rejects(() => b.deleteCard("alpha", card.id), /ReadOnlyBoardError/);
});

Deno.test("doneColumn — the column named Done (any case), else the last", () => {
  assert.equal(doneColumn(["Todo", "DONE", "Archive"]), "DONE");
  assert.equal(doneColumn(["Backlog", "Now", "Shipped"]), "Shipped");
  assert.equal(doneColumn([]), undefined);
  assert.equal(isDoneColumn(["Todo", "Done"], "Done"), true);
  assert.equal(isDoneColumn(["Todo", "Done"], "Todo"), false);
});

Deno.test("columnForDone — done picks the Done column, open leaves it for the first, a contradiction throws", () => {
  const cols = ["Todo", "Doing", "Done"];
  assert.equal(columnForDone(cols, "Doing", undefined, true), "Done");
  assert.equal(columnForDone(cols, "Done", undefined, false), "Todo");
  assert.equal(columnForDone(cols, "Doing", undefined, false), "Doing");
  assert.equal(columnForDone(cols, "Todo", "Doing"), "Doing");
  assert.equal(columnForDone(cols, "Todo", "Done", true), "Done");
  assert.throws(() => columnForDone(cols, "Todo", "Doing", true), /Done column is “Done”/);
  assert.throws(() => columnForDone(cols, "Todo", "Done", false));
  // Open goes to the first column that isn't Done, even when Done comes first.
  assert.equal(columnForDone(["Done", "Todo", "Doing"], "Done", undefined, false), "Todo");
  assert.equal(columnForDone(["Backlog", "Ship"], "Ship", undefined, false), "Backlog");
  // A board whose only column is Done has nowhere to reopen a card to.
  assert.throws(() => columnForDone(["Done"], "Done", undefined, false), /only column is its Done column “Done”/);
  assert.throws(() => columnForDone(["Inbox"], "Inbox", undefined, false), /only column/);
  assert.equal(columnForDone(["Done"], "Done", undefined, true), "Done");
});

Deno.test("patchCard / addCard — moving into the Done column sets the stored flag, out of it clears it; one card.move", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  const row = () => fs.files.get(`alpha/tickets/${card.id}/row.toml`) as string;
  events.length = 0;
  const done = await b.patchCard("alpha", card.id, { column: "Done", position: 1 });
  assert.equal(done.done, true);
  assert.match(row(), /done = true/);
  assert.equal((await b.getCard("alpha", card.id))!.done, true);
  await b.patchCard("alpha", card.id, { column: "Doing" });
  assert.match(row(), /done = false/);
  assert.deepEqual(events.map((e) => e.kind), ["card.move", "card.move"]);
  // A title edit leaves the flag alone.
  await b.patchCard("alpha", card.id, { title: "y" });
  assert.match(row(), /done = false/);

  const shipped = await b.addCard("alpha", "Done", "shipped");
  assert.equal(shipped.done, true);
  assert.match(fs.files.get(`alpha/tickets/${shipped.id}/row.toml`) as string, /done = true/);
});

Deno.test("getBoard — a stored done flag that disagrees with the column reads by the column, and isn't rewritten", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha", ["Backlog", "Now", "Shipped"]);
  const card = await b.addCard("alpha", "Now", "x");
  const path = `alpha/tickets/${card.id}/row.toml`;
  const stale = (fs.files.get(path) as string).replace("done = false", "done = true");
  fs.files.set(path, stale);
  assert.equal((await b.getBoard("alpha")).cards[0].done, false);
  assert.equal(fs.files.get(path), stale);
  await b.moveCard("alpha", card.id, "Shipped"); // no "Done": the last column is
  assert.equal((await b.getBoard("alpha")).cards[0].done, true);
});

Deno.test("Card.subtasks — counted from the description by getBoard, addCard, patchCard and editCard", async () => {
  const { b } = mk();
  await b.initBoard("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x", { description: "## Subtasks\n\n- [x] a\n- [ ] b" });
  assert.deepEqual(card.subtasks, { done: 1, total: 2 });
  assert.deepEqual((await b.getBoard("alpha")).cards[0].subtasks, { done: 1, total: 2 });
  const patched = await b.patchCard("alpha", card.id, { description: "- [x] a\n- [x] b\n- [ ] c" });
  assert.deepEqual(patched.subtasks, { done: 2, total: 3 });
  const edited = await b.editCard("alpha", card.id, { description: (d) => d.replace("- [ ] c", "- [x] c") });
  assert.deepEqual(edited.subtasks, { done: 3, total: 3 });
  assert.deepEqual((await b.getBoard("alpha")).cards[0].subtasks, { done: 3, total: 3 });
  const plain = await b.addCard("alpha", "Todo", "y");
  assert.deepEqual(plain.subtasks, { done: 0, total: 0 });
});
