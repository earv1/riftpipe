import assert from "node:assert/strict";
import { ARCHIVED_AT } from "./archive.ts";
import { cardsToReread, changedCardIds, columnForDone, createBoard, type LoadedBoard } from "./boardCore.ts";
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

Deno.test("addCard — assignee: cleaned, the row's assignee field, in card.create and the Card; none = no field", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  events.length = 0;
  const card = await b.addCard("alpha", "Todo", "t", { assignee: "  unseen " });
  assert.equal(card.assignee, "unseen");
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/row.toml`), 'assignee = "unseen"\ncolumn = "Todo"\ndone = false\nposition = 0\n');
  assert.deepEqual(events, [{ kind: "card.create", data: { id: card.id, column: "Todo", title: "t", assignee: "unseen" }, project: "alpha" }]);
  assert.equal((await b.getBoard("alpha")).cards[0].assignee, "unseen");

  const none = await b.addCard("alpha", "Todo", "u", { assignee: " " });
  assert.equal(none.assignee, null);
  assert.ok(!(fs.files.get(`alpha/tickets/${none.id}/row.toml`) as string).includes("assignee"));
  await assert.rejects(() => b.addCard("alpha", "Todo", "v", { assignee: "x".repeat(65) }), /invalid assignee/);
});

Deno.test("editCard — assignee: patches only that field (a peer's other fields stay), logs card.assign; same name = no-op; null deletes it", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "t", { tags: ["p1"] });
  const rowPath = `alpha/tickets/${card.id}/row.toml`;
  // A peer's edits merged in meanwhile (per-field LWW): another column, a field this app doesn't know.
  await fs.write(rowPath, (fs.files.get(rowPath) as string).replace('column = "Todo"', 'column = "Doing"') + 'x-reviewer = "ann"\n');
  events.length = 0;

  const after = await b.editCard("alpha", card.id, { assignee: "everyone" });
  assert.equal(after.assignee, "everyone");
  assert.equal(after.column, "Doing");
  assert.equal(fs.files.get(rowPath), 'assignee = "everyone"\ncolumn = "Doing"\ndone = false\nposition = 0\ntag-p1 = true\nx-reviewer = "ann"\n');
  assert.deepEqual(events, [{ kind: "card.assign", data: { id: card.id, assignee: "everyone" }, project: "alpha" }]);

  events.length = 0;
  await b.editCard("alpha", card.id, { assignee: " everyone" });
  await b.editCard("alpha", card.id, { title: "t2" });
  assert.equal((await b.getCard("alpha", card.id))?.assignee, "everyone", "an edit without assignee keeps it");
  assert.deepEqual(events.filter((e) => e.kind === "card.assign"), []);

  const cleared = await b.editCard("alpha", card.id, { assignee: null });
  assert.equal(cleared.assignee, null);
  assert.ok(!(fs.files.get(rowPath) as string).includes("assignee"));
  assert.deepEqual(events[events.length - 1], { kind: "card.assign", data: { id: card.id, assignee: null }, project: "alpha" });

  const rowBefore = fs.files.get(rowPath);
  await assert.rejects(() => b.editCard("alpha", card.id, { column: "Done", assignee: "a\u0000b" }), /invalid assignee/);
  assert.equal(fs.files.get(rowPath), rowBefore, "a bad assignee writes nothing");
});

Deno.test("archiveCard / unarchiveCard — the assignee goes with the card; a late tickets/<id>/row.toml's assignee wins on the archived card", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin", { assignee: "unseen" });
  await b.archiveCard("alpha", c.id, "2026-12-09T10:00:00.000Z");
  assert.ok((fs.files.get(`alpha/archive/${c.id}/row.toml`) as string).includes('assignee = "unseen"'));
  assert.equal((await b.listArchive("alpha"))[0].assignee, "unseen");

  await fs.write(`alpha/tickets/${c.id}/row.toml`, 'assignee = "everyone"\n');
  assert.equal((await b.getArchivedCardDetail("alpha", c.id))?.assignee, "everyone");
  await fs.remove(`alpha/tickets/${c.id}/row.toml`);
  assert.equal((await b.getArchivedCardDetail("alpha", c.id))?.assignee, "unseen");

  const back = await b.unarchiveCard("alpha", c.id);
  assert.equal(back.assignee, "unseen");
  assert.equal((await b.getCard("alpha", c.id))?.assignee, "unseen");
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

Deno.test("archiveCard — moves the whole folder to archive/<id>/ (card.md last), deletes tickets/<id>/ (card.md first, row.toml last), logs card.archive", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin", { tags: ["p1"], description: "body" });
  await b.addComment("alpha", c.id, "hi", "me");
  await b.addAttachment("alpha", c.id, "a.bin", new Uint8Array([1, 2, 3]));
  const cardMdText = fs.files.get(`alpha/tickets/${c.id}/card.md`) as string;
  const ops: string[] = [];
  const write = fs.write.bind(fs), writeBytes = fs.writeBytes.bind(fs), remove = fs.remove.bind(fs);
  fs.write = async (p: string, t: string) => { ops.push("w " + p); return await write(p, t); };
  fs.writeBytes = async (p: string, d: Uint8Array) => { ops.push("w " + p); return await writeBytes(p, d); };
  fs.remove = async (p: string) => { ops.push("r " + p); return await remove(p); };
  events.length = 0;

  const result = await b.archiveCard("alpha", c.id, "2026-12-09T10:00:00.000Z");

  assert.ok(![...fs.files.keys()].some((k) => k.startsWith(`alpha/tickets/${c.id}/`)));
  assert.equal(fs.files.get(`alpha/archive/${c.id}/card.md`), cardMdText);
  assert.equal(cardMdText, "# fin\n\nbody\n");
  const commentFiles = [...fs.files.keys()].filter((k) => k.startsWith(`alpha/archive/${c.id}/comments/`));
  assert.equal(commentFiles.length, 1);
  assert.equal(fs.files.get(commentFiles[0]), "hi");
  assert.deepEqual(fs.files.get(`alpha/archive/${c.id}/attachments/a.bin`), new Uint8Array([1, 2, 3]));
  const row = fs.files.get(`alpha/archive/${c.id}/row.toml`) as string;
  assert.ok(row.includes('column = "Done"'));
  assert.ok(row.includes("tag-p1 = true"));
  assert.ok(row.includes(`${ARCHIVED_AT} = "2026-12-09T10:00:00.000Z"`));

  const archiveCardMdIdx = ops.indexOf(`w alpha/archive/${c.id}/card.md`);
  assert.ok(archiveCardMdIdx >= 0);
  const archiveWrites = ops.filter((o) => o.startsWith(`w alpha/archive/${c.id}/`));
  assert.equal(archiveWrites[archiveWrites.length - 1], `w alpha/archive/${c.id}/card.md`);
  for (const o of archiveWrites) if (o !== `w alpha/archive/${c.id}/card.md`) assert.ok(ops.indexOf(o) < archiveCardMdIdx);
  const removes = ops.filter((o) => o.startsWith("r "));
  assert.equal(removes[0], `r alpha/tickets/${c.id}/card.md`);
  assert.equal(removes[removes.length - 1], `r alpha/tickets/${c.id}/row.toml`);
  assert.ok(ops.indexOf(removes[0]) > archiveCardMdIdx);

  assert.deepEqual(events[events.length - 1], { kind: "card.archive", data: { id: c.id, title: "fin" }, project: "alpha" });
  assert.equal(result.archivedAt, "2026-12-09T10:00:00.000Z");
  assert.equal(result.done, true);
});

Deno.test("archiveCard — rejects a card outside Done, an archived one and a missing one, writing nothing", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const todo = await b.addCard("alpha", "Todo", "t");
  let before = new Map(fs.files);
  await assert.rejects(() => b.archiveCard("alpha", todo.id), /not the Done column/);
  assert.deepEqual(fs.files, before);

  const done = await b.addCard("alpha", "Done", "d");
  await b.archiveCard("alpha", done.id);
  before = new Map(fs.files);
  await assert.rejects(() => b.archiveCard("alpha", done.id), /already archived/);
  assert.deepEqual(fs.files, before);

  await assert.rejects(() => b.archiveCard("alpha", "tk_00000000"), /no card/);
});

Deno.test("getBoard — archived cards leave the board and are counted; an archive dir still arriving (no card.md) hides nothing", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const d1 = await b.addCard("alpha", "Done", "d1");
  await b.addCard("alpha", "Done", "d2");
  const t1 = await b.addCard("alpha", "Todo", "t1");
  await b.archiveCard("alpha", d1.id);

  let board = await b.getBoard("alpha");
  assert.equal(board.cards.length, 2);
  assert.ok(!board.cards.some((c) => c.id === d1.id));
  assert.equal(board.archived, 1);
  assert.deepEqual(board.leftovers, []);

  await fs.write(`alpha/archive/${t1.id}/row.toml`, 'column = "Done"\n');
  board = await b.getBoard("alpha");
  assert.ok(board.cards.some((c) => c.id === t1.id));
  assert.equal(board.archived, 1);

  assert.equal(await b.getCard("alpha", d1.id), null);
  assert.equal(await b.getCardDetail("alpha", d1.id), null);
  await assert.rejects(() => b.editCard("alpha", d1.id, { title: "x" }), /no card/);
  await assert.rejects(() => b.setTags("alpha", d1.id, ["x"], []), /no card/);
});

Deno.test("archiveDone — every Done card, one archived-at; listArchive newest first; [] when Done is empty", async () => {
  const { b } = mk();
  await b.initBoard("alpha", "Alpha");
  await b.addCard("alpha", "Done", "d1");
  await b.addCard("alpha", "Done", "d2");
  const t1 = await b.addCard("alpha", "Todo", "t1");

  const archived = await b.archiveDone("alpha");
  assert.deepEqual(archived.map((c) => c.title), ["d1", "d2"]);
  assert.equal(archived[0].archivedAt, archived[1].archivedAt);
  assert.ok((await b.getBoard("alpha")).cards.some((c) => c.id === t1.id));
  assert.deepEqual((await b.listArchive("alpha")).map((c) => c.title), ["d2", "d1"]);
  assert.deepEqual(await b.archiveDone("alpha"), []);

  const d3 = await b.addCard("alpha", "Done", "d3");
  await b.archiveCard("alpha", d3.id, "2099-01-01T00:00:00.000Z");
  assert.deepEqual((await b.listArchive("alpha")).map((c) => c.title), ["d3", "d2", "d1"]);
});

Deno.test("a late edit after archiving stays off the board, shows in the archived card, and Reopen keeps it", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin", { tags: ["p1"], description: "body" });
  const hi = await b.addComment("alpha", c.id, "hi", "me");
  await b.addAttachment("alpha", c.id, "a.bin", new Uint8Array([1, 2, 3]));
  await b.archiveCard("alpha", c.id);

  // Edits that beat the delete.
  await fs.write(`alpha/tickets/${c.id}/card.md`, "# fin late\n\nbody late\n");
  await fs.write(`alpha/tickets/${c.id}/comments/2099-01-01T00-00-00.000Z__late.md`, "late");
  await fs.write(`alpha/tickets/${c.id}/row.toml`, 'column = "Done"\ndone = true\nposition = 0\ntag-late = true\ntag-p1 = true\n');

  const board = await b.getBoard("alpha");
  assert.ok(!board.cards.some((x) => x.id === c.id));
  assert.deepEqual(board.leftovers, []);
  assert.equal(board.archived, 1);

  const archiveList = await b.listArchive("alpha");
  assert.equal(archiveList.length, 1);
  assert.equal(archiveList[0].title, "fin late");
  assert.deepEqual(archiveList[0].tags, ["late", "p1"]);
  assert.equal(archiveList[0].done, true);

  const detail = await b.getArchivedCardDetail("alpha", c.id);
  assert.equal(detail!.description, "body late");
  assert.deepEqual(detail!.comments.map((x) => x.text), ["hi", "late"]);
  assert.deepEqual(detail!.attachments, [{ name: "a.bin", path: `archive/${c.id}/attachments/a.bin` }]);

  const live = await b.addCard("alpha", "Todo", "live");
  assert.equal(await b.getArchivedCardDetail("alpha", live.id), null);

  events.length = 0;
  const reopened = await b.unarchiveCard("alpha", c.id);
  assert.equal(reopened.column, "Todo");
  assert.equal(reopened.done, false);

  const afterBoard = await b.getBoard("alpha");
  const found = afterBoard.cards.find((x) => x.id === c.id);
  assert.ok(found);
  assert.equal(found!.title, "fin late");
  assert.equal(found!.column, "Todo");
  assert.deepEqual(found!.tags, ["late", "p1"]);

  assert.ok(![...fs.files.keys()].some((k) => k.startsWith(`alpha/archive/${c.id}/`)));
  assert.ok(fs.files.has(`alpha/tickets/${c.id}/attachments/a.bin`));
  assert.ok(fs.files.has(`alpha/tickets/${c.id}/comments/${hi.id}.md`));
  assert.ok(fs.files.has(`alpha/tickets/${c.id}/comments/2099-01-01T00-00-00.000Z__late.md`));
  const ticketsRow = fs.files.get(`alpha/tickets/${c.id}/row.toml`) as string;
  assert.ok(!ticketsRow.includes(ARCHIVED_AT));
  assert.deepEqual(events[events.length - 1], { kind: "card.unarchive", data: { id: c.id, title: "fin late", to: "Todo" }, project: "alpha" });
});

Deno.test("unarchiveCard — to the bottom of the first open column; a Done-only board or a live card throws, nothing written", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  await b.addCard("alpha", "Todo", "t0");
  await b.addCard("alpha", "Todo", "t1");
  const d = await b.addCard("alpha", "Done", "d");
  const cardMdText = fs.files.get(`alpha/tickets/${d.id}/card.md`) as string;
  await b.archiveCard("alpha", d.id);

  const reopened = await b.unarchiveCard("alpha", d.id);
  assert.equal(reopened.column, "Todo");
  assert.equal(reopened.position, 2);
  const row = fs.files.get(`alpha/tickets/${d.id}/row.toml`) as string;
  assert.ok(row.includes("done = false"));
  assert.ok(!row.includes(ARCHIVED_AT));
  assert.equal(fs.files.get(`alpha/tickets/${d.id}/card.md`), cardMdText);

  const { fs: fs2, b: b2 } = mk({ "alpha/board.md": "# Solo\n\n- Done\n" });
  const solo = await b2.addCard("alpha", "Done", "solo");
  await b2.archiveCard("alpha", solo.id);
  const before = new Map(fs2.files);
  await assert.rejects(() => b2.unarchiveCard("alpha", solo.id), /only column/);
  assert.deepEqual(fs2.files, before);

  const live = await b.addCard("alpha", "Todo", "live2");
  await assert.rejects(() => b.unarchiveCard("alpha", live.id), /no archived card/);
});

Deno.test("addCard — an id in the archive is drawn again", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  await fs.write("alpha/archive/tk_00000001/card.md", "# archived\n");
  const draws = [1, 2].map((n) => (n + 0.5) / 4_294_967_296);
  const random = Math.random;
  Math.random = () => draws.shift() ?? random();
  try {
    const card = await b.addCard("alpha", "Todo", "fresh");
    assert.equal(card.id, "tk_00000002");
    assert.equal(draws.length, 0);
  } finally {
    Math.random = random;
  }
  assert.equal(fs.files.get("alpha/archive/tk_00000001/card.md"), "# archived\n");
});

Deno.test("archiveCard — a file that arrives or changes during the move stays in tickets/<id>/ as a late file; the unchanged copies go", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin", { tags: ["p1"], description: "body" });
  const hi = await b.addComment("alpha", c.id, "hi", "me");
  await b.addAttachment("alpha", c.id, "a.bin", new Uint8Array([1, 2, 3]));
  await b.addAttachment("alpha", c.id, "b.bin", new Uint8Array([4]));
  const t = (rel: string) => `alpha/tickets/${c.id}/${rel}`;
  const LATE = "comments/2099-01-01T00-00-00.000Z__peer.md";
  const write = fs.write.bind(fs);
  // A peer's edits merge in after the copy loop, while the archive's row.toml is written.
  fs.write = async (p: string, text: string) => {
    if (p === `alpha/archive/${c.id}/row.toml`) {
      await write(t(LATE), "late");
      await fs.writeBytes(t("attachments/a.bin"), new Uint8Array([9, 9]));
      await write(t("row.toml"), (fs.files.get(t("row.toml")) as string) + "tag-late = true\n");
    }
    return await write(p, text);
  };

  await b.archiveCard("alpha", c.id);

  assert.ok(await b.isArchived("alpha", c.id));
  assert.equal(fs.files.get(t(LATE)), "late");
  assert.deepEqual(fs.files.get(t("attachments/a.bin")), new Uint8Array([9, 9]));
  assert.ok((fs.files.get(t("row.toml")) as string).includes("tag-late = true"));
  for (const gone of ["card.md", `comments/${hi.id}.md`, "attachments/b.bin"]) assert.equal(fs.files.has(t(gone)), false, gone);
  assert.deepEqual(fs.files.get(`alpha/archive/${c.id}/attachments/a.bin`), new Uint8Array([1, 2, 3]));
  assert.equal(fs.files.has(`alpha/archive/${c.id}/${LATE}`), false);

  const board = await b.getBoard("alpha");
  assert.ok(!board.cards.some((x) => x.id === c.id));
  assert.deepEqual(board.leftovers, []);
  const detail = await b.getArchivedCardDetail("alpha", c.id);
  assert.deepEqual(detail!.comments.map((x) => x.text), ["hi", "late"]);
  assert.deepEqual(detail!.attachments.map((a) => a.path), [`tickets/${c.id}/attachments/a.bin`, `archive/${c.id}/attachments/b.bin`]);
  assert.deepEqual(detail!.tags, ["late", "p1"]);

  await b.unarchiveCard("alpha", c.id);
  const back = await b.getCardDetail("alpha", c.id);
  assert.deepEqual(back!.comments.map((x) => x.text), ["hi", "late"]);
  assert.deepEqual(fs.files.get(t("attachments/a.bin")), new Uint8Array([9, 9]));
  assert.deepEqual(fs.files.get(t("attachments/b.bin")), new Uint8Array([4]));
});

Deno.test("archiveCard — a card.md edit that lands while the archive's card.md is written stays as the late text", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin", { description: "body" });
  const write = fs.write.bind(fs);
  fs.write = async (p: string, text: string) => {
    const out = await write(p, text);
    if (p === `alpha/archive/${c.id}/card.md`) await write(`alpha/tickets/${c.id}/card.md`, "# fin\n\nbody, later\n");
    return out;
  };
  await b.archiveCard("alpha", c.id);
  assert.equal(fs.files.get(`alpha/archive/${c.id}/card.md`), "# fin\n\nbody\n");
  assert.equal(fs.files.get(`alpha/tickets/${c.id}/card.md`), "# fin\n\nbody, later\n");
  assert.equal((await b.getArchivedCardDetail("alpha", c.id))!.description, "body, later");
  assert.ok(!(await b.getBoard("alpha")).cards.some((x) => x.id === c.id));
});

Deno.test("patchCard — a title or description edit on a card whose card.md is gone (archived, deleted) throws no card, writing nothing", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const archived = await b.addCard("alpha", "Done", "fin", { description: "body" });
  await b.archiveCard("alpha", archived.id);
  const deleted = await b.addCard("alpha", "Todo", "gone");
  await b.deleteCard("alpha", deleted.id);
  const before = new Map(fs.files);
  for (const id of [archived.id, deleted.id]) {
    await assert.rejects(() => b.patchCard("alpha", id, { title: "typed" }), new RegExp(`no card ${id}`));
    await assert.rejects(() => b.patchCard("alpha", id, { description: "typed" }), new RegExp(`no card ${id}`));
  }
  assert.deepEqual(fs.files, before);
  assert.equal((await b.getArchivedCardDetail("alpha", archived.id))!.description, "body");
});

Deno.test("archiveCard interrupted before the archive's card.md: the live card is intact, nothing archived; a retry completes", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin", { description: "body" });
  await b.addComment("alpha", c.id, "hi", "me");
  const write = fs.write.bind(fs);
  fs.write = async (p: string, text: string) => {
    if (p === `alpha/archive/${c.id}/card.md`) throw new Error("tab closed");
    return await write(p, text);
  };
  await assert.rejects(() => b.archiveCard("alpha", c.id), /tab closed/);
  assert.ok(fs.files.has(`alpha/archive/${c.id}/row.toml`));
  assert.equal(await b.isArchived("alpha", c.id), false);
  const board = await b.getBoard("alpha");
  assert.deepEqual(board.cards.map((x) => [x.id, x.column]), [[c.id, "Done"]]);
  assert.equal(board.archived, 0);
  const live = await b.getCardDetail("alpha", c.id);
  assert.equal(live!.description, "body");
  assert.deepEqual(live!.comments.map((x) => x.text), ["hi"]);

  fs.write = write;
  await b.archiveCard("alpha", c.id);
  assert.ok(await b.isArchived("alpha", c.id));
  assert.ok(![...fs.files.keys()].some((k) => k.startsWith(`alpha/tickets/${c.id}/`)));
  const detail = await b.getArchivedCardDetail("alpha", c.id);
  assert.equal(detail!.description, "body");
  assert.deepEqual(detail!.comments.map((x) => x.text), ["hi"]);
});

Deno.test("archiveCard interrupted while deleting tickets/<id>/: archived, off the board, no leftovers; the rest reads through and Reopen keeps it", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin", { description: "body" });
  await b.addComment("alpha", c.id, "hi", "me");
  await b.addAttachment("alpha", c.id, "a.bin", new Uint8Array([1, 2, 3]));
  const remove = fs.remove.bind(fs);
  fs.remove = async (p: string) => {
    if (p.startsWith(`alpha/tickets/${c.id}/`) && !p.endsWith("/card.md")) throw new Error("tab closed");
    return await remove(p);
  };
  await assert.rejects(() => b.archiveCard("alpha", c.id), /tab closed/);
  fs.remove = remove;
  assert.equal(fs.files.has(`alpha/tickets/${c.id}/card.md`), false);
  assert.ok(fs.files.has(`alpha/tickets/${c.id}/row.toml`));
  assert.ok(await b.isArchived("alpha", c.id));
  const board = await b.getBoard("alpha");
  assert.deepEqual(board.cards, []);
  assert.deepEqual(board.leftovers, []);
  assert.equal(board.archived, 1);
  const detail = await b.getArchivedCardDetail("alpha", c.id);
  assert.equal(detail!.title, "fin");
  assert.deepEqual(detail!.comments.map((x) => x.text), ["hi"]);
  await assert.rejects(() => b.archiveCard("alpha", c.id), /already archived/);

  await b.unarchiveCard("alpha", c.id);
  const back = await b.getCardDetail("alpha", c.id);
  assert.equal(back!.description, "body");
  assert.deepEqual(back!.comments.map((x) => x.text), ["hi"]);
  assert.deepEqual(back!.attachments.map((a) => a.name), ["a.bin"]);
  assert.ok(![...fs.files.keys()].some((k) => k.startsWith(`alpha/archive/${c.id}/`)));
});

Deno.test("a late comment alone next to the archived card's deleted card.md: no leftovers, no half card; the archived card shows it", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin", { description: "body" });
  await b.archiveCard("alpha", c.id);
  await fs.write(`alpha/tickets/${c.id}/comments/2099-01-01T00-00-00.000Z__peer.md`, "late");
  assert.ok(fs.deleted.has(`alpha/tickets/${c.id}/card.md`));
  const board = await b.getBoard("alpha");
  assert.deepEqual(board.cards, []);
  assert.deepEqual(board.leftovers, []);
  const detail = await b.getArchivedCardDetail("alpha", c.id);
  assert.equal(detail!.title, "fin");
  assert.equal(detail!.description, "body");
  assert.deepEqual(detail!.comments.map((x) => x.text), ["late"]);
});

Deno.test("a late attachment in tickets/<id>/ wins over the archive's copy of the same name, and Reopen keeps it", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin");
  await b.addAttachment("alpha", c.id, "a.bin", new Uint8Array([1, 2, 3]));
  await b.archiveCard("alpha", c.id);
  await fs.writeBytes(`alpha/tickets/${c.id}/attachments/a.bin`, new Uint8Array([7]));
  const detail = await b.getArchivedCardDetail("alpha", c.id);
  assert.deepEqual(detail!.attachments, [{ name: "a.bin", path: `tickets/${c.id}/attachments/a.bin` }]);
  assert.deepEqual(await b.readAttachment("alpha", detail!.attachments[0].path), new Uint8Array([7]));
  await b.unarchiveCard("alpha", c.id);
  assert.deepEqual(fs.files.get(`alpha/tickets/${c.id}/attachments/a.bin`), new Uint8Array([7]));
  assert.equal(fs.files.has(`alpha/archive/${c.id}/attachments/a.bin`), false);
});

Deno.test("archiveCard / unarchiveCard — the card's sketch (canvas/<writer>.md) moves with it, as text", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin");
  const stroke = 'riftpipe-canvas v1\n{"seq":0,"points":[[0,0],[1,1]]}\n';
  await fs.write(`alpha/tickets/${c.id}/canvas/w1.md`, stroke);
  const writes: string[] = [];
  const write = fs.write.bind(fs);
  fs.write = async (p: string, text: string) => { writes.push(p); return await write(p, text); };
  await b.archiveCard("alpha", c.id);
  assert.equal(fs.files.get(`alpha/archive/${c.id}/canvas/w1.md`), stroke);
  assert.ok(writes.includes(`alpha/archive/${c.id}/canvas/w1.md`));
  assert.equal(fs.files.has(`alpha/tickets/${c.id}/canvas/w1.md`), false);
  await b.unarchiveCard("alpha", c.id);
  assert.equal(fs.files.get(`alpha/tickets/${c.id}/canvas/w1.md`), stroke);
  assert.equal(fs.files.has(`alpha/archive/${c.id}/canvas/w1.md`), false);
});

Deno.test("deleteCard / deleteAttachment / deleteComment on an archived card throw, deleting and logging nothing", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin");
  const hi = await b.addComment("alpha", c.id, "hi", "me");
  await b.addAttachment("alpha", c.id, "a.bin", new Uint8Array([1]));
  await b.archiveCard("alpha", c.id);
  // A late comment and attachment a stale pop-up could still show.
  await fs.write(`alpha/tickets/${c.id}/comments/${hi.id}.md`, "hi");
  await fs.writeBytes(`alpha/tickets/${c.id}/attachments/a.bin`, new Uint8Array([2]));
  const before = new Map(fs.files);
  events.length = 0;
  const archived = new RegExp(`${c.id} is archived: reopen it first`);
  await assert.rejects(() => b.deleteCard("alpha", c.id), archived);
  await assert.rejects(() => b.deleteAttachment("alpha", c.id, "a.bin"), archived);
  await assert.rejects(() => b.deleteComment("alpha", c.id, hi.id), archived);
  assert.deepEqual(fs.files, before);
  assert.deepEqual(events, []);
});

Deno.test("archiveCard — archive/<id>/ files an interrupted reopen left, which the card has since dropped, don't come back", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const c = await b.addCard("alpha", "Done", "fin");
  const hi = await b.addComment("alpha", c.id, "hi", "me");
  await b.archiveCard("alpha", c.id);
  const remove = fs.remove.bind(fs);
  fs.remove = async (p: string) => {
    if (p.startsWith(`alpha/archive/${c.id}/`) && !p.endsWith("/card.md")) throw new Error("tab closed");
    return await remove(p);
  };
  await assert.rejects(() => b.unarchiveCard("alpha", c.id), /tab closed/);
  fs.remove = remove;
  const stale = `alpha/archive/${c.id}/comments/${hi.id}.md`;
  assert.ok(fs.files.has(stale));
  assert.equal(await b.isArchived("alpha", c.id), false);

  await b.deleteComment("alpha", c.id, hi.id);
  await b.moveCard("alpha", c.id, "Done");
  await b.archiveCard("alpha", c.id);
  assert.equal(fs.files.has(stale), false);
  assert.deepEqual((await b.getArchivedCardDetail("alpha", c.id))!.comments, []);
  assert.ok(fs.files.has(`alpha/archive/${c.id}/row.toml`));
});

// ── patchBoard: a reload after a change rereads only the changed cards (tk_76692241) ──

/** A board `alpha` with `n` cards, and the board-relative paths each write or delete since the
 *  last `take()` (what the app's `watch` hears). */
const watched = async (n: number) => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const ids: string[] = [];
  for (let i = 0; i < n; i++) ids.push((await b.addCard("alpha", "Todo", `card ${i}`)).id);
  let paths: string[] = [];
  for (const op of ["write", "writeBytes", "remove"] as const) {
    const f = fs[op].bind(fs) as (p: string, x?: never) => Promise<never>;
    (fs as unknown as Record<string, unknown>)[op] = (p: string, x?: never) => {
      paths.push(p.slice("alpha/".length));
      return f(p, x);
    };
  }
  const take = () => {
    const out = paths;
    paths = [];
    return out;
  };
  return { fs, b, ids, take };
};

/** A loaded board with its cards in id order (`patchBoard` appends a new card; a reload lists
 *  them as the directory does). */
const byId = (l: LoadedBoard) => ({ ...l, board: { ...l.board, cards: [...l.board.cards].sort((x, y) => x.id.localeCompare(y.id)) } });

/** Patch `loaded` with the changes `take()` returns, as the app's reload does, and check it reads
 *  as a full reload would. */
const patchAndCompare = async (b: ReturnType<typeof mk>["b"], loaded: LoadedBoard, paths: string[]) => {
  const ids = cardsToReread(loaded, paths);
  assert.ok(ids !== null, `patchable: ${paths.join(", ")}`);
  const patched = await b.patchBoard("alpha", loaded, ids);
  assert.deepEqual(byId(patched), byId(await b.loadBoard("alpha")));
  return patched;
};

Deno.test("changedCardIds — a card's files name its id; anything else is a full reload", () => {
  assert.deepEqual(changedCardIds(["tickets/tk_1/card.md", "tickets/tk_1/row.toml", "archive/tk_2/card.md", "tickets/tk_3/comments/x.md"]), new Set(["tk_1", "tk_2", "tk_3"]));
  assert.deepEqual(changedCardIds([]), new Set());
  for (const p of ["board.md", "riftpipe-board.toml", "", "tickets/tk_1", "tickets/.tmp/x", "tickets//card.md", "other/tk_1/card.md"]) {
    assert.equal(changedCardIds(["tickets/tk_1/card.md", p]), null, p);
  }
});

Deno.test("cardsToReread — up to 16 cards or half the board; more is a full reload (a resync's batch)", async () => {
  const { b } = await watched(40);
  const loaded = await b.loadBoard("alpha");
  const paths = (n: number) => Array.from({ length: n }, (_, i) => `tickets/tk_${i}/card.md`);
  assert.equal(cardsToReread(loaded, paths(20))?.size, 20);
  assert.equal(cardsToReread(loaded, paths(21)), null);
  const small = await (await watched(2)).b.loadBoard("alpha");
  assert.equal(cardsToReread(small, paths(16))?.size, 16);
  assert.equal(cardsToReread(small, paths(17)), null);
});

Deno.test("patchBoard — an edited card is reread, the others kept as they were, `loaded` untouched", async () => {
  const { b, ids, take } = await watched(3);
  const loaded = await b.loadBoard("alpha");
  take();
  await b.patchCard("alpha", ids[1], { title: "renamed", description: "- [x] a\n- [ ] b\n" });
  const patched = await patchAndCompare(b, loaded, take());
  const card = patched.board.cards.find((c) => c.id === ids[1])!;
  assert.equal(card.title, "renamed");
  assert.deepEqual(card.subtasks, { done: 1, total: 2 });
  assert.equal(patched.board.cards.find((c) => c.id === ids[0]), loaded.board.cards.find((c) => c.id === ids[0]), "an unchanged card is the same object");
  assert.equal(loaded.board.cards.find((c) => c.id === ids[1])!.title, "card 1");
});

Deno.test("patchBoard — a new card shows; one whose row.toml hasn't landed yet shows too, then moves to its row", async () => {
  const { fs, b, take } = await watched(2);
  let loaded = await b.loadBoard("alpha");
  take();
  const c = await b.addCard("alpha", "Doing", "new");
  loaded = await patchAndCompare(b, loaded, take());
  assert.equal(loaded.board.cards.find((x) => x.id === c.id)!.column, "Doing");

  // A peer's add lands card.md first, row.toml after: each is its own change.
  const row = fs.files.get(`alpha/tickets/${c.id}/row.toml`) as string;
  await b.deleteCard("alpha", c.id);
  loaded = await patchAndCompare(b, loaded, take());
  await fs.write(`alpha/tickets/${c.id}/card.md`, "# from a peer\n");
  loaded = await patchAndCompare(b, loaded, take());
  await fs.write(`alpha/tickets/${c.id}/row.toml`, row);
  loaded = await patchAndCompare(b, loaded, take());
  assert.equal(loaded.board.cards.find((x) => x.id === c.id)!.column, "Doing");
});

Deno.test("patchBoard — moves between columns and within one: column, position and done follow row.toml", async () => {
  const { b, ids, take } = await watched(3);
  let loaded = await b.loadBoard("alpha");
  take();
  await b.moveCard("alpha", ids[0], "Done");
  const paths = take();
  assert.deepEqual(paths.filter((p) => !p.startsWith("events/")), [`tickets/${ids[0]}/row.toml`]);
  loaded = await patchAndCompare(b, loaded, paths);
  const moved = loaded.board.cards.find((c) => c.id === ids[0])!;
  assert.equal(moved.column, "Done");
  assert.equal(moved.done, true);
  await b.patchCard("alpha", ids[2], { position: -1 });
  loaded = await patchAndCompare(b, loaded, take());
  assert.equal(loaded.board.cards.find((c) => c.id === ids[2])!.position, -1);
  await b.editCard("alpha", ids[0], { done: false, addTags: ["perf"] });
  loaded = await patchAndCompare(b, loaded, take());
  assert.deepEqual(loaded.board.cards.find((c) => c.id === ids[0])!.tags, ["perf"]);
});

Deno.test("patchBoard — a delete drops the card after each of its files' changes; a kept file makes it a leftover until cleaned", async () => {
  const { fs, b, ids, take } = await watched(3);
  let loaded = await b.loadBoard("alpha");
  take();
  // Every step of the delete, patched one change at a time (card.md goes first).
  await b.addComment("alpha", ids[0], "hi", "me");
  loaded = await patchAndCompare(b, loaded, take());
  await b.deleteCard("alpha", ids[0]);
  for (const p of take()) loaded = await patchAndCompare(b, loaded, [p]);
  assert.equal(loaded.board.cards.some((c) => c.id === ids[0]), false);
  assert.deepEqual(loaded.board.leftovers, []);

  // A concurrent comment kept by edit-beats-delete: a leftover, dropped once it is cleaned.
  await fs.remove(`alpha/tickets/${ids[1]}/card.md`);
  await fs.write(`alpha/tickets/${ids[1]}/comments/late.md`, "late");
  loaded = await patchAndCompare(b, loaded, take());
  assert.deepEqual(loaded.board.leftovers, [ids[1]]);
  assert.equal(loaded.board.cards.some((c) => c.id === ids[1]), false);
  await b.cleanLeftovers("alpha", ids[1]);
  loaded = await patchAndCompare(b, loaded, take());
  assert.deepEqual(loaded.board.leftovers, []);
  assert.deepEqual(loaded.board.cards.map((c) => c.id), [ids[2]]);
});

Deno.test("patchBoard — archive and reopen: the card leaves and comes back, the archived count follows", async () => {
  const { b, ids, take } = await watched(2);
  let loaded = await b.loadBoard("alpha");
  take();
  await b.moveCard("alpha", ids[0], "Done");
  await b.archiveCard("alpha", ids[0]);
  loaded = await patchAndCompare(b, loaded, take());
  assert.equal(loaded.board.archived, 1);
  assert.equal(loaded.board.cards.some((c) => c.id === ids[0]), false);
  await b.unarchiveCard("alpha", ids[0]);
  loaded = await patchAndCompare(b, loaded, take());
  assert.equal(loaded.board.archived, 0);
  assert.equal(loaded.board.cards.find((c) => c.id === ids[0])!.column, "Todo");
});

Deno.test("patchBoard — a card this board never had (a sibling tab on another board) changes nothing", async () => {
  const { b } = await watched(2);
  const loaded = await b.loadBoard("alpha");
  const patched = await b.patchBoard("alpha", loaded, ["tk_00000000"]);
  assert.deepEqual(patched, loaded);
});

Deno.test("loadBoard/patchBoard — a Doing card's worker: the newest “started:” comment's author and their newest comment", async () => {
  const { fs, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const busy = await b.addCard("alpha", "Doing", "busy");
  const todo = await b.addCard("alpha", "Todo", "waiting");
  const idle = await b.addCard("alpha", "Doing", "nobody");
  const say = (id: string, stem: string, text: string) => fs.write(`alpha/tickets/${id}/comments/${stem}.md`, text);
  await say(busy.id, "2026-12-01T10-00-00.000Z__agent-a", "started: agent-a on it");
  await say(busy.id, "2026-12-01T11-00-00.000Z__agent-b", "a note");
  await say(busy.id, "2026-12-01T12-00-00.000Z__agent-a", "progress");
  await say(todo.id, "2026-12-01T10-00-00.000Z__agent-a", "started: not in Doing");
  await say(idle.id, "2026-12-01T10-00-00.000Z__agent-a", "just a comment");
  let loaded = await b.loadBoard("alpha");
  const by = (id: string) => loaded.board.cards.find((c) => c.id === id)!;
  assert.deepEqual(by(busy.id).worker, { who: "agent-a", startedAt: "2026-12-01T10:00:00.000Z", lastCommentAt: "2026-12-01T12:00:00.000Z" });
  assert.equal(by(todo.id).worker, undefined);
  assert.equal(by(idle.id).worker, undefined);

  await say(busy.id, "2026-12-01T13-00-00.000Z__agent-b", "Started: taking over");
  loaded = await b.patchBoard("alpha", loaded, [busy.id]);
  assert.deepEqual(by(busy.id).worker, { who: "agent-b", startedAt: "2026-12-01T13:00:00.000Z", lastCommentAt: "2026-12-01T13:00:00.000Z" });

  await b.moveCard("alpha", busy.id, "Done");
  loaded = await b.patchBoard("alpha", loaded, [busy.id]);
  assert.equal(by(busy.id).worker, undefined);
});

Deno.test("addColumn — before Done in board.md, other lines kept; logs column.add; a taken name writes nothing", async () => {
  const md = "# Alpha\n\nrepo: earv1/riftpipe\n\n- Todo\n- Doing\n- Done\n";
  const { fs, events, b } = mk({ "alpha/board.md": md });
  assert.deepEqual(await b.addColumn("alpha", "  Review "), ["Todo", "Doing", "Review", "Done"]);
  const after = "# Alpha\n\nrepo: earv1/riftpipe\n\n- Todo\n- Doing\n- Review\n- Done\n";
  assert.equal(fs.files.get("alpha/board.md"), after);
  assert.deepEqual(events, [{ kind: "column.add", data: { column: "Review" }, project: "alpha" }]);
  events.length = 0;
  await assert.rejects(() => b.addColumn("alpha", "review"), /there is already a column “Review”/);
  assert.equal(fs.files.get("alpha/board.md"), after);
  assert.deepEqual(events, []);
});

Deno.test("renameColumn — board.md and every card in it, no card.move; logs column.rename", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  const one = await b.addCard("alpha", "Doing", "one");
  const two = await b.addCard("alpha", "Doing", "two");
  const other = await b.addCard("alpha", "Todo", "other");
  events.length = 0;
  assert.deepEqual(await b.renameColumn("alpha", "Doing", "In progress"), ["Todo", "In progress", "Done"]);
  assert.equal(fs.files.get("alpha/board.md"), "# Alpha\n\n- Todo\n- In progress\n- Done\n");
  const board = await b.getBoard("alpha");
  assert.deepEqual(board.cards.filter((c) => c.column === "In progress").map((c) => c.id).sort(), [one.id, two.id].sort());
  assert.equal(board.cards.find((c) => c.id === other.id)?.column, "Todo");
  assert.ok((fs.files.get(`alpha/tickets/${one.id}/row.toml`) as string).includes('column = "In progress"'));
  assert.deepEqual(events, [{ kind: "column.rename", data: { from: "Doing", to: "In progress", cards: 2 }, project: "alpha" }]);
  await assert.rejects(() => b.renameColumn("alpha", "Nope", "X"), /no column “Nope”/);
});

Deno.test("moveColumn — reorders board.md, logs column.move; removeColumn — only an empty column", async () => {
  const { fs, events, b } = mk();
  await b.initBoard("alpha", "Alpha");
  await b.addCard("alpha", "Doing", "busy");
  events.length = 0;
  assert.deepEqual(await b.moveColumn("alpha", "Done", 0), ["Done", "Todo", "Doing"]);
  assert.equal(fs.files.get("alpha/board.md"), "# Alpha\n\n- Done\n- Todo\n- Doing\n");
  assert.deepEqual(events, [{ kind: "column.move", data: { column: "Done", to: 0 }, project: "alpha" }]);
  events.length = 0;
  await assert.rejects(() => b.removeColumn("alpha", "Doing"), /“Doing” still holds a card: move or archive it first/);
  assert.deepEqual(await b.removeColumn("alpha", "Todo"), ["Done", "Doing"]);
  assert.equal(fs.files.get("alpha/board.md"), "# Alpha\n\n- Done\n- Doing\n");
  assert.deepEqual(events, [{ kind: "column.remove", data: { column: "Todo" }, project: "alpha" }]);
});

Deno.test("column edits — no board.md yet (still syncing): each throws and writes nothing", async () => {
  const { fs, events, b } = mk();
  const syncing = /the board is still syncing: try again in a moment/;
  await assert.rejects(() => b.addColumn("alpha", "Review"), syncing);
  await assert.rejects(() => b.renameColumn("alpha", "Doing", "In progress"), syncing);
  await assert.rejects(() => b.moveColumn("alpha", "Done", 0), syncing);
  await assert.rejects(() => b.removeColumn("alpha", "Todo"), syncing);
  assert.equal(fs.files.size, 0);
  assert.deepEqual(events, []);
});

Deno.test("column edits — one that would change which column is Done is refused, writing nothing", async () => {
  const doneMoves = /the Done column instead of “(Done|Shipped)”/;
  const refused = async (md: string, edit: (b: ReturnType<typeof mk>["b"]) => Promise<unknown>, what: string) => {
    const { fs, events, b } = mk({ "alpha/board.md": md });
    await assert.rejects(() => edit(b), doneMoves, what);
    assert.equal(fs.files.get("alpha/board.md"), md, what);
    assert.deepEqual(events, [], what);
  };
  // Removing the empty Done column: Doing, now last, would be Done (and its cards with it).
  await refused("# A\n\n- Todo\n- Doing\n- Done\n", (b) => b.removeColumn("alpha", "Done"), "remove Done");
  // Renaming Done when a column follows it: that one, the last, would be Done.
  await refused("# A\n\n- Todo\n- Done\n- Later\n", (b) => b.renameColumn("alpha", "Done", "Finished"), "rename Done");
  // No column named Done (the last is Done): moving the last column, or another behind it.
  await refused("# A\n\n- Backlog\n- Now\n- Shipped\n", (b) => b.moveColumn("alpha", "Shipped", 0), "move the last");
  await refused("# A\n\n- Backlog\n- Now\n- Shipped\n", (b) => b.moveColumn("alpha", "Now", 2), "move behind the last");
  await refused("# A\n\n- Backlog\n- Now\n- Shipped\n", (b) => b.removeColumn("alpha", "Shipped"), "remove the last");
  // …and a column named Done, added or renamed, would take over from Shipped.
  await refused("# A\n\n- Backlog\n- Shipped\n", (b) => b.addColumn("alpha", "done"), "add Done");
  await refused("# A\n\n- Backlog\n- Now\n- Shipped\n", (b) => b.renameColumn("alpha", "Now", "Done"), "rename into Done");
  // Renaming the Done column where it is the last keeps it Done.
  const { b } = mk({ "alpha/board.md": "# A\n\n- Todo\n- Done\n" });
  assert.deepEqual(await b.renameColumn("alpha", "Done", "Finished"), ["Todo", "Finished"]);
});
