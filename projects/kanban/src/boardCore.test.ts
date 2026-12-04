import assert from "node:assert/strict";
import { createBoard, migrationMessage } from "./boardCore.ts";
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
  const b = createBoard({ fs, fsOf: fsOf(fs), boardId: () => "b1", logEvent: async (kind, data, project) => { events.push({ kind, data, project }); } });
  return { fs, events, b };
};
/** Decode a memFs file (migrateRootBoard moves files as bytes, not text). */
const text = (v: string | Uint8Array | undefined): string | undefined =>
  typeof v === "string" || v === undefined ? v : new TextDecoder().decode(v);

Deno.test("getBoard — a project with no board.md yet is the default board, titled by its slug, nothing written", async () => {
  const { fs, b } = mk();
  const board = await b.getBoard("alpha");
  assert.equal(board.title, "alpha");
  assert.deepEqual(board.columns, ["Todo", "Doing", "Done"]);
  assert.equal(fs.files.size, 0);
});

Deno.test("createProject — writes <slug>/board.md, logs project.create", async () => {
  const { fs, events, b } = mk();
  const slug = await b.createProject("alpha", "Alpha App");
  assert.equal(slug, "alpha");
  assert.equal(fs.files.get("alpha/board.md"), "# Alpha App\n\n- Todo\n- Doing\n- Done\n");
  assert.deepEqual(events, [{ kind: "project.create", data: { title: "Alpha App", columns: ["Todo", "Doing", "Done"] }, project: "alpha" }]);

  await b.createProject("beta", "", ["Backlog", " Now "]);
  assert.equal(fs.files.get("beta/board.md"), "# beta\n\n- Backlog\n- Now\n");

  await assert.rejects(() => b.createProject("alpha", "x"), /already exists/);
  await assert.rejects(() => b.createProject("Tickets", "x"));
  await assert.rejects(() => b.createProject("tickets", "x"));
  await assert.rejects(() => b.createProject("a", "x", []));
  await assert.rejects(() => b.createProject("a", "x", ["A", "A"]));
});

Deno.test("listProjects — every <slug>/board.md, not a ticket-only dir or a root board", async () => {
  const { b } = mk({ "zed/tickets/x/card.md": "# X\n", "board.md": "# Root\n\n- Todo\n" });
  await b.createProject("alpha", "Alpha App");
  await b.createProject("beta", "", ["Backlog", " Now "]);
  assert.deepEqual(await b.listProjects(), [{ slug: "alpha", title: "Alpha App" }, { slug: "beta", title: "beta" }]);
});

Deno.test("renameProject — rewrites the board.md title, logs project.rename", async () => {
  const { fs, events, b } = mk();
  await b.createProject("alpha", "Alpha App");
  events.length = 0;
  await b.renameProject("alpha", "Renamed");
  assert.equal(fs.files.get("alpha/board.md"), "# Renamed\n\n- Todo\n- Doing\n- Done\n");
  assert.deepEqual(events, [{ kind: "project.rename", data: { title: "Renamed" }, project: "alpha" }]);
  await assert.rejects(() => b.renameProject("nope", "x"), /no project/);
});

Deno.test("getAllBoards — every project, loaded, with its project set", async () => {
  const { b } = mk();
  await b.createProject("alpha", "Alpha App");
  await b.createProject("beta", "", ["Backlog", " Now "]);
  const boards = await b.getAllBoards(await b.listProjects());
  assert.deepEqual(boards.map((x) => x.project), ["alpha", "beta"]);
});

Deno.test("addCard — writes card.md/row.toml, positions in order, logs card.create with the project (not in the data)", async () => {
  const { fs, events, b } = mk();
  await b.createProject("alpha", "Alpha");
  events.length = 0;
  const card = await b.addCard("alpha", "Todo", "x");
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# x\n");
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/row.toml`), 'column = "Todo"\ndone = false\nposition = 0\n');
  assert.deepEqual(events, [{ kind: "card.create", data: { id: card.id, column: "Todo", title: "x" }, project: "alpha" }]);

  const second = await b.addCard("alpha", "Todo", "y");
  assert.equal(second.position, 1);
});

Deno.test("addCard — tags: cleaned, as row fields, in the returned Card", async () => {
  const { fs, b } = mk();
  await b.createProject("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "t", { tags: ["Bug", "ungroomed"] });
  assert.equal(
    fs.files.get(`alpha/tickets/${card.id}/row.toml`),
    'column = "Todo"\ndone = false\nposition = 0\ntag-bug = true\ntag-ungroomed = true\n',
  );
  assert.deepEqual((await b.getBoard("alpha")).cards[0].tags, ["bug", "ungroomed"]);
});

Deno.test("setTags — adds/removes row fields and a card.tag event; no-op change logs nothing; rejects a missing card", async () => {
  const { fs, events, b } = mk();
  await b.createProject("alpha", "Alpha");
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
  await b.createProject("alpha", "Alpha");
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
  await b.createProject("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  events.length = 0;
  await b.patchCard("alpha", card.id, { column: "Doing" });
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/row.toml`), 'column = "Doing"\ndone = false\nposition = 0\n');
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# x\n");
  assert.deepEqual(events, [{ kind: "card.move", data: { id: card.id, from: "Todo", to: "Doing" }, project: "alpha" }]);
});

Deno.test("patchCard — title change rewrites card.md, settles one card.edit event", async () => {
  const { fs, events, b } = mk();
  await b.createProject("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  events.length = 0;
  await b.patchCard("alpha", card.id, { title: "y" });
  await b.flushPendingEdits();
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# y\n");
  assert.deepEqual(events, [{ kind: "card.edit", data: { id: card.id, field: "title", value: "y" }, project: "alpha" }]);
});

Deno.test("addComment — writes <project>/tickets/<id>/comments/<ts>__<author>.md, trimmed", async () => {
  const { fs, b } = mk();
  await b.createProject("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  const comment = await b.addComment("alpha", card.id, " hi ", "Agent 7");
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/comments/${comment.id}.md`), "hi");
  assert.ok(comment.id.endsWith("__agent-7"));
});

Deno.test("deleteCard — removes card.md and row.toml", async () => {
  const { fs, b } = mk();
  await b.createProject("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "x");
  await b.deleteCard("alpha", card.id);
  const remaining = [...fs.files.keys()].filter((k) => k.startsWith(`alpha/tickets/${card.id}/`));
  assert.deepEqual(remaining, []);
});

Deno.test("migrateRootBoard — a titled root board and its ticket move into a project; idempotent after", async () => {
  const { fs, events, b } = mk({
    "board.md": "# My Board\n\n- Todo\n- Done\n",
    "tickets/tk_a1/card.md": "# A\n",
    "tickets/tk_a1/row.toml": 'column = "Done"\ndone = true\nposition = 0\n',
    "tickets/tk_a1/comments/2024-01-01T00-00-00Z__ann.md": "hi",
  });
  const result = await b.migrateRootBoard();
  assert.deepEqual(result, { slug: "my-board", cards: 1, alreadyMoved: 0, orphans: 0, left: [] });
  assert.equal(fs.files.get("my-board/board.md"), "# My Board\n\n- Todo\n- Done\n");
  assert.equal(text(fs.files.get("my-board/tickets/tk_a1/card.md")), "# A\n");
  assert.equal(text(fs.files.get("my-board/tickets/tk_a1/row.toml")), 'column = "Done"\ndone = true\nposition = 0\n');
  assert.equal(text(fs.files.get("my-board/tickets/tk_a1/comments/2024-01-01T00-00-00Z__ann.md")), "hi");
  assert.ok(![...fs.files.keys()].some((k) => k.startsWith("tickets/") || k === "board.md"));
  const board = await b.getBoard("my-board");
  assert.equal(board.cards.find((c) => c.id === "tk_a1")?.column, "Done");
  assert.deepEqual(events, [{ kind: "project.migrate", data: { title: "My Board", cards: 1 }, project: "my-board" }]);

  events.length = 0;
  assert.equal(await b.migrateRootBoard(), null);
  assert.deepEqual(events, []);
});

Deno.test("migrateRootBoard — a root board with no `- ` columns gets the default set", async () => {
  const { fs, b } = mk({ "board.md": "# Old board\n\n## Todo\n" });
  await b.migrateRootBoard();
  assert.equal(fs.files.get("old-board/board.md"), "# Old board\n\n- Todo\n- Doing\n- Done\n");
});

Deno.test("migrateRootBoard — tickets with no board.md fall back to slug main, titled Main", async () => {
  const { fs, b } = mk({ "tickets/tk_b1/card.md": "# B\n", "tickets/tk_b1/row.toml": 'column = "Todo"\ndone = false\nposition = 0\n' });
  const result = await b.migrateRootBoard();
  assert.deepEqual(result, { slug: "main", cards: 1, alreadyMoved: 0, orphans: 0, left: [] });
  assert.equal(fs.files.get("main/board.md"), "# Main\n\n- Todo\n- Doing\n- Done\n");
});

Deno.test("migrateRootBoard — an existing project's board.md and tickets are never overwritten", async () => {
  const { fs, b } = mk();
  await b.createProject("my-board", "Mine", ["X"]);
  await fs.write("board.md", "# My Board\n\n- Todo\n");
  await fs.write("tickets/tk_b1/card.md", "# B\n");
  await fs.write("tickets/tk_b1/row.toml", 'column = "Todo"\ndone = false\nposition = 0\n');
  await fs.write("my-board/tickets/tk_c1/card.md", "existing\n");
  await fs.write("tickets/tk_c1/card.md", "different\n");
  const result = await b.migrateRootBoard();
  assert.deepEqual(result, { slug: "my-board", cards: 1, alreadyMoved: 1, orphans: 0, left: [] });
  assert.equal(fs.files.get("my-board/board.md"), "# Mine\n\n- X\n");
  assert.equal(text(fs.files.get("my-board/tickets/tk_b1/card.md")), "# B\n");
  assert.equal(fs.files.get("my-board/tickets/tk_c1/card.md"), "existing\n");
  assert.ok(![...fs.files.keys()].some((k) => k.startsWith("tickets/")), "the root copies are gone");
});

Deno.test("migrateRootBoard — a stale copy of an already-moved board writes nothing into any project", async () => {
  // Another device moved the board into "old" (and edited/deleted cards since); this device's
  // root copy is out of date.
  const { fs, events, b } = mk({
    "old/board.md": "# Old\n\n- Todo\n- Done\n",
    "old/tickets/tk_a1/card.md": "# A, edited since\n",
    "old/tickets/tk_a1/row.toml": 'column = "Done"\ndone = true\nposition = 0\n',
    "board.md": "# Old\n\n- Todo\n",
    "tickets/tk_a1/card.md": "# A\n",
    "tickets/tk_a1/row.toml": 'column = "Todo"\ndone = false\nposition = 0\n',
    "tickets/tk_b2/card.md": "# B (deleted in old since)\n",
    "tickets/tk_b2/row.toml": 'column = "Todo"\n',
    "tickets/tk_c3/row.toml": 'column = "Todo"\n', // a deleted card's leftover row
  });
  fs.deleted.add("old/tickets/tk_b2/card.md");
  const before = new Map([...fs.files].filter(([k]) => k.startsWith("old/")));
  const result = await b.migrateRootBoard();
  assert.deepEqual(result, { slug: "old", cards: 0, alreadyMoved: 2, orphans: 1, left: [] });
  assert.deepEqual(new Map([...fs.files].filter(([k]) => k.startsWith("old/"))), before, "no project file written");
  assert.ok(![...fs.files.keys()].some((k) => k.startsWith("tickets/") || k === "board.md"), "the root copy is gone");
  assert.deepEqual(events, [], "nothing moved, nothing logged");
});

Deno.test("migrateRootBoard — no root board.md and projects exist: no main project; tickets no project has stay", async () => {
  const { fs, b } = mk({
    "alpha/board.md": "# Alpha\n\n- Todo\n",
    "alpha/tickets/tk_a1/card.md": "# A\n",
    "tickets/tk_a1/card.md": "# A (root copy)\n",
    "tickets/tk_z9/card.md": "# Z\n",
    "tickets/tk_z9/row.toml": 'column = "Todo"\n',
  });
  const result = await b.migrateRootBoard();
  assert.deepEqual(result, { slug: null, cards: 0, alreadyMoved: 1, orphans: 0, left: ["tk_z9"] });
  assert.ok(![...fs.files.keys()].some((k) => k.startsWith("main/")), "no main project");
  assert.equal(fs.files.get("tickets/tk_z9/card.md"), "# Z\n");
  assert.equal(fs.files.get("tickets/tk_a1/card.md"), undefined);
  assert.equal(await b.hasRootBoard(), true);
});

Deno.test("hasRootBoard — a root board.md or a root ticket", async () => {
  assert.equal(await mk({ "alpha/board.md": "# A\n" }).b.hasRootBoard(), false);
  assert.equal(await mk({ "board.md": "# A\n" }).b.hasRootBoard(), true);
  assert.equal(await mk({ "tickets/tk_a1/row.toml": "" }).b.hasRootBoard(), true);
});

Deno.test("migrateRootBoard — carries the root votes.wal into the project's via deps.migrateVotes", async () => {
  const fs = memFs({ "board.md": "# My Board\n\n- Todo\n" });
  const calls: [string, string][] = [];
  const b = createBoard({
    fs,
    fsOf: fsOf(fs),
    boardId: () => "b1",
    logEvent: async () => {},
    migrateVotes: async (from, to) => { calls.push([from, to]); },
  });
  await b.migrateRootBoard();
  assert.deepEqual(calls, [["votes.wal", "my-board/votes.wal"]]);
  assert.ok(fs.files.has("my-board/migrated-from-root.toml"), "the marker records the replay");

  // The root board comes back (a stale peer, an old-version peer): the votes are not replayed again.
  await fs.write("board.md", "# My Board\n\n- Todo\n");
  await b.migrateRootBoard();
  assert.equal(calls.length, 1);
});

Deno.test("migrateRootBoard — an untitled or unslugifiable title falls back to slug main", async () => {
  const { fs, b } = mk({ "board.md": "# ***\n- Todo\n" });
  const result = await b.migrateRootBoard();
  assert.deepEqual(result, { slug: "main", cards: 0, alreadyMoved: 0, orphans: 0, left: [] });
  assert.equal(fs.files.get("main/board.md"), "# ***\n- Todo\n");
});

Deno.test("migrationMessage — says what moved, what was skipped, and what stays", () => {
  assert.match(migrationMessage(null), /^Nothing to move/);
  assert.equal(migrationMessage({ slug: "old", cards: 1, alreadyMoved: 0, orphans: 0, left: [] }), "Moved 1 card into project “old”.");
  assert.equal(
    migrationMessage({ slug: null, cards: 0, alreadyMoved: 2, orphans: 1, left: ["tk_z9"] }),
    "2 cards already in a project: only the old copy was removed. Removed the leftover files of 1 card deleted before. " +
      "1 card left at the tree root (tk_z9): no old board.md names a project for them.",
  );
});

Deno.test("editCard — one row patch and one card.md write for a move, done, tags, title and an appended description", async () => {
  const { fs, events, b } = mk();
  await b.createProject("alpha", "Alpha");
  const other = await b.addCard("alpha", "Doing", "other");
  const card = await b.addCard("alpha", "Todo", "a", { tags: ["ungroomed"], description: "Old." });
  const writes: string[] = [];
  const write = fs.write;
  fs.write = async (p, c) => { writes.push(p); await write(p, c); };
  events.length = 0;
  const out = await b.editCard("alpha", card.id, {
    title: "A",
    description: (d) => d + "\n\nMore.",
    column: "Doing",
    done: true,
    addTags: ["p1"],
    removeTags: ["ungroomed"],
  });
  assert.deepEqual(writes, [`alpha/tickets/${card.id}/row.toml`, `alpha/tickets/${card.id}/card.md`]);
  assert.equal(fs.files.get(`alpha/tickets/${card.id}/card.md`), "# A\n\nOld.\n\nMore.\n");
  assert.deepEqual({ column: out.column, position: out.position, done: out.done, tags: out.tags }, {
    column: "Doing", position: other.position + 1, done: true, tags: ["p1"],
  });
  assert.deepEqual(events.map((e) => e.kind), ["card.move", "card.check", "card.tag"]);
  await b.flushPendingEdits();
  assert.deepEqual(events.slice(3).map((e) => e.data.field), ["title", "description"]);
});

Deno.test("editCard — an unknown column or a bad tag throws with nothing written", async () => {
  const { fs, b } = mk();
  await b.createProject("alpha", "Alpha");
  const card = await b.addCard("alpha", "Todo", "a");
  const before = new Map(fs.files);
  await assert.rejects(() => b.editCard("alpha", card.id, { title: "X", column: "Nope" }), /no column/);
  await assert.rejects(() => b.editCard("alpha", card.id, { title: "X", column: "Doing", addTags: ["!!"] }), /invalid tag/);
  await assert.rejects(() => b.editCard("alpha", "tk_00000000", { title: "X" }), /no card/);
  assert.deepEqual(fs.files, before);
});

Deno.test("addCard — a column the board lacks throws, nothing written", async () => {
  const { fs, b } = mk();
  await b.createProject("alpha", "Alpha", ["Todo", "Done"]);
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
    fs: backing,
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
